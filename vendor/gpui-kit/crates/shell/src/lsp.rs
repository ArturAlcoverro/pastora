// HERDR: a language server client for the script editor: TypeScript and JavaScript, through vtsls.
//
// A server runs per project (the folder of the file's nearest tsconfig.json, jsconfig.json or
// package.json) and every editor of that project shares it; it stops when its last editor goes. An
// editor's document is sent in full on each change. The server's answers feed gpui-base's providers
// (completion, hover, definition) and the diagnostics it publishes go to the editor's DiagnosticSet,
// which draws them underlined. gpui-base keeps the completion menu's and the popovers' state but draws
// none of them: overlay.rs does. A definition in another file is handed to the script as an `open`
// event, since only the script knows how to open a file. Pastora's editor asks for all this with
// `EditorState.new({ lsp: { file } })`.
//
// Positions: the server counts columns in UTF-16 code units, gpui-base in chars. Everything that
// crosses goes through `to_lsp` and `from_lsp`.

mod overlay;
pub(crate) use overlay::EditorOverlay;

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fmt::Write as _,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::{Rc, Weak},
    sync::{Arc, Mutex},
};

use anyhow::{Result, anyhow};
use gpui::{App, AppContext as _, Entity, Subscription, Task, Window};
use gpui_base::input::{
    CompletionProvider, DefinitionProvider, EditorState, HoverProvider, InputEvent, Rope, RopeExt,
};
use lsp_types as lsp;
use serde_json::{Value, json};

/// The program that answers.
const SERVER: &str = "vtsls";
/// Characters after which the server has something to offer before a word starts.
const TRIGGERS: &[char] = &['.', '"', '\'', '`', '/', '@', '<', '#'];
/// The completion menu shows the best of what the server offers, at most this many.
const MAX_COMPLETIONS: usize = 100;

/// The language a server answers for, by the file's extension, or the editor's language name.
fn language_id(language: &str, file: &str) -> Option<&'static str> {
    let ext = Path::new(file).extension().and_then(|ext| ext.to_str()).unwrap_or(language);
    Some(match ext {
        "ts" | "mts" | "cts" | "typescript" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" | "javascript" => "javascript",
        "jsx" => "javascriptreact",
        _ => return None,
    })
}

/// The project a file belongs to: the nearest folder above it with a TypeScript or npm project file.
fn project_root(file: &Path) -> PathBuf {
    file.ancestors()
        .skip(1)
        .find(|dir| ["tsconfig.json", "jsconfig.json", "package.json"].iter().any(|name| dir.join(name).is_file()))
        .or_else(|| file.parent())
        .unwrap_or(file)
        .to_path_buf()
}

/// The server's program: on the PATH, or where Node's version managers and package managers install
/// global commands. Opened from the Finder, the app has the login shell's PATH, and nvm, say, is set
/// up in .zshrc, which only interactive shells read.
fn find_server() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let on_path = std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect::<Vec<_>>()).unwrap_or_default();
    // nvm's versions, newest first.
    let mut nvm: Vec<PathBuf> = std::fs::read_dir(home.join(".nvm/versions/node"))
        .map(|versions| versions.flatten().map(|version| version.path().join("bin")).collect())
        .unwrap_or_default();
    let version = |dir: &PathBuf| -> Vec<u64> {
        let name = dir.parent().and_then(Path::file_name).and_then(|name| name.to_str()).unwrap_or("");
        name.trim_start_matches('v').split('.').map(|part| part.parse().unwrap_or(0)).collect()
    };
    nvm.sort_by_key(|dir| std::cmp::Reverse(version(dir)));
    let usual = [
        home.join(".volta/bin"),
        home.join("Library/pnpm"),
        home.join(".local/share/pnpm"),
        home.join(".bun/bin"),
        home.join(".npm-global/bin"),
        home.join(".local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    on_path.into_iter().chain(nvm).chain(usual).map(|dir| dir.join(SERVER)).find(|program| program.is_file())
}

fn file_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&byte) {
            uri.push(byte as char);
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

/// The path of a `file://` URI, or `None` for any other.
fn uri_path(uri: &str) -> Option<String> {
    let encoded = uri.strip_prefix("file://")?.as_bytes();
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut i = 0;
    while i < encoded.len() {
        let hex = |at: usize| encoded.get(at).and_then(|b| (*b as char).to_digit(16));
        match (encoded[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(high), Some(low)) => {
                bytes.push((high * 16 + low) as u8);
                i += 3;
            }
            (byte, ..) => {
                bytes.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(bytes).ok()
}

/// A byte offset of `text` as the server counts it.
fn to_lsp(text: &Rope, offset: usize) -> lsp::Position {
    let offset = offset.min(text.len());
    let row = text.offset_to_point(offset).row;
    let column = text.slice_line(row).byte_to_utf16_idx(offset - text.line_start_offset(row));
    lsp::Position::new(row as u32, column as u32)
}

/// A server's position as gpui-base takes it, its column in chars.
fn from_lsp(text: &Rope, position: lsp::Position) -> lsp::Position {
    let row = position.line as usize;
    if row >= text.lines_len() {
        return position;
    }
    let line = text.slice_line(row);
    let byte = line.utf16_to_byte_idx((position.character as usize).min(line.len_utf16()));
    lsp::Position::new(position.line, line.byte_to_char_idx(byte) as u32)
}

fn from_lsp_range(text: &Rope, range: lsp::Range) -> lsp::Range {
    lsp::Range::new(from_lsp(text, range.start), from_lsp(text, range.end))
}

// The server process.

type Reply = async_channel::Sender<std::result::Result<Value, String>>;

#[derive(Default)]
struct Pending {
    replies: Mutex<HashMap<i64, Reply>>,
    /// Each open document's diagnostics, by path.
    diagnostics: Mutex<HashMap<String, async_channel::Sender<lsp::PublishDiagnosticsParams>>>,
}

struct Server {
    outgoing: async_channel::Sender<Value>,
    pending: Arc<Pending>,
    next_id: Cell<i64>,
    child: RefCell<Child>,
    /// Paths open on this server: a second editor of one of them goes without.
    open: RefCell<HashSet<String>>,
}

thread_local! {
    static SERVERS: RefCell<HashMap<PathBuf, Weak<Server>>> = RefCell::default();
    /// Said once: without the program, editors simply have no language features.
    static MISSING_SAID: Cell<bool> = const { Cell::new(false) };
}

impl Server {
    /// The project's server, started if it isn't running.
    fn for_project(root: &Path) -> Option<Rc<Self>> {
        if let Some(server) = SERVERS.with_borrow(|servers| servers.get(root).and_then(Weak::upgrade)) {
            return Some(server);
        }
        match Self::start(root) {
            Ok(server) => {
                let server = Rc::new(server);
                SERVERS.with_borrow_mut(|servers| {
                    servers.retain(|_, server| server.strong_count() > 0);
                    servers.insert(root.to_path_buf(), Rc::downgrade(&server));
                });
                Some(server)
            }
            Err(error) => {
                if !MISSING_SAID.replace(true) {
                    tracing::warn!("no language server for the editor: `{SERVER} --stdio`: {error}");
                }
                None
            }
        }
    }

    fn start(root: &Path) -> Result<Self> {
        let server = find_server().ok_or_else(|| anyhow!("not on the PATH nor where Node's version managers put it"))?;
        // Its folder first on the PATH: the script starts with `#!/usr/bin/env node`, and the node it
        // was installed with is beside it.
        let mut path = std::env::var_os("PATH").unwrap_or_default();
        if let Some(dir) = server.parent() {
            path = std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&path)))
                .unwrap_or(path);
        }
        let mut child = Command::new(&server)
            .arg("--stdio")
            .env("PATH", path)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let pending = Arc::new(Pending::default());
        let (outgoing, queue) = async_channel::unbounded::<Value>();

        // Nothing goes before the server has answered `initialize`: what's sent meanwhile waits.
        let (initialized, on_initialized) = async_channel::bounded(1);
        pending.replies.lock().unwrap().insert(0, initialized);
        let initialize = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": initialize_params(root) });
        std::thread::Builder::new().name("lsp-writer".into()).spawn(move || {
            if write_message(&mut stdin, &initialize).is_err() || !matches!(on_initialized.recv_blocking(), Ok(Ok(_))) {
                return;
            }
            let _ = write_message(&mut stdin, &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }));
            while let Ok(message) = queue.recv_blocking() {
                if write_message(&mut stdin, &message).is_err() {
                    break;
                }
            }
        })?;
        let (reader_pending, answers) = (pending.clone(), outgoing.clone());
        std::thread::Builder::new()
            .name("lsp-reader".into())
            .spawn(move || read_loop(BufReader::new(stdout), &reader_pending, &answers))?;

        Ok(Self { outgoing, pending, next_id: Cell::new(0), child: RefCell::new(child), open: RefCell::default() })
    }

    fn notify(&self, method: &str, params: Value) {
        let _ = self.outgoing.try_send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn request(&self, method: &str, params: Value) -> impl Future<Output = Result<Value>> + Send + 'static {
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let (reply, answer) = async_channel::bounded(1);
        self.pending.replies.lock().unwrap().insert(id, reply);
        let _ = self.outgoing.try_send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        async move {
            match answer.recv().await {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(error)) => Err(anyhow!("{error}")),
                Err(_) => Err(anyhow!("the language server stopped")),
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.outgoing.close();
        let mut child = self.child.borrow_mut();
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn initialize_params(root: &Path) -> Value {
    let root = file_uri(&root.to_string_lossy());
    json!({
        "processId": std::process::id(),
        "rootUri": root,
        "workspaceFolders": [{ "uri": root, "name": "root" }],
        "capabilities": {
            "workspace": { "configuration": true, "workspaceFolders": true },
            "textDocument": {
                "synchronization": { "dynamicRegistration": false },
                "completion": {
                    "completionItem": {
                        "snippetSupport": false,
                        "labelDetailsSupport": true,
                        "resolveSupport": { "properties": ["additionalTextEdits", "detail", "documentation"] },
                    },
                    "contextSupport": true,
                },
                "hover": { "contentFormat": ["markdown", "plaintext"] },
                "definition": { "linkSupport": true },
                "publishDiagnostics": { "versionSupport": true },
            },
        },
    })
}

fn write_message(out: &mut impl Write, message: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
    out.write_all(&body)?;
    out.flush()
}

fn read_message(input: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0; length?];
    input.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn read_loop(mut input: impl BufRead, pending: &Pending, outgoing: &async_channel::Sender<Value>) {
    while let Some(message) = read_message(&mut input) {
        let method = message.get("method").and_then(Value::as_str);
        match (method, message.get("id")) {
            // The server asks: settings get empty answers (its defaults), anything else none.
            (Some(method), Some(id)) => {
                let result = if method == "workspace/configuration" {
                    let items = message["params"]["items"].as_array().map_or(0, Vec::len);
                    Value::Array(vec![json!({}); items])
                } else {
                    Value::Null
                };
                let _ = outgoing.try_send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
            }
            (Some("textDocument/publishDiagnostics"), None) => {
                let Ok(params) = serde_json::from_value::<lsp::PublishDiagnosticsParams>(message["params"].clone()) else {
                    continue;
                };
                let Some(path) = uri_path(params.uri.as_str()) else { continue };
                if let Some(document) = pending.diagnostics.lock().unwrap().get(&path) {
                    let _ = document.try_send(params);
                }
            }
            (None, Some(id)) => {
                let Some(reply) = id.as_i64().and_then(|id| pending.replies.lock().unwrap().remove(&id)) else {
                    continue;
                };
                let answer = match message.get("error") {
                    Some(error) => Err(error.get("message").and_then(Value::as_str).unwrap_or("error").to_owned()),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = reply.try_send(answer);
            }
            _ => {}
        }
    }
    // The server is gone: whatever waits for it gets an error.
    pending.replies.lock().unwrap().clear();
}

// A document open on a server.

pub(crate) struct Document {
    server: Rc<Server>,
    path: String,
    uri: String,
    version: Cell<i32>,
    /// The text the server has.
    synced: RefCell<Rope>,
}

impl Document {
    fn open(path: &str, language_id: &str, text: &Rope) -> Option<(Rc<Self>, async_channel::Receiver<lsp::PublishDiagnosticsParams>)> {
        let server = Server::for_project(&project_root(Path::new(path)))?;
        if !server.open.borrow_mut().insert(path.to_owned()) {
            return None;
        }
        let (publish, diagnostics) = async_channel::unbounded();
        server.pending.diagnostics.lock().unwrap().insert(path.to_owned(), publish);
        let uri = file_uri(path);
        server.notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri, "languageId": language_id, "version": 1, "text": text.to_string() } }),
        );
        let document = Self { server, path: path.to_owned(), uri, version: Cell::new(1), synced: RefCell::new(text.clone()) };
        Some((Rc::new(document), diagnostics))
    }

    /// Sends the text if the server's copy is behind.
    fn sync(&self, text: &Rope) {
        if *self.synced.borrow() == *text {
            return;
        }
        let version = self.version.get() + 1;
        self.version.set(version);
        self.server.notify(
            "textDocument/didChange",
            json!({ "textDocument": { "uri": self.uri, "version": version }, "contentChanges": [{ "text": text.to_string() }] }),
        );
        *self.synced.borrow_mut() = text.clone();
    }

    /// A request about a position of `text`, synced first.
    fn ask(&self, method: &str, text: &Rope, offset: usize, extra: Value) -> impl Future<Output = Result<Value>> + Send + 'static {
        self.sync(text);
        let mut params = json!({ "textDocument": { "uri": self.uri }, "position": to_lsp(text, offset) });
        if let (Some(params), Value::Object(extra)) = (params.as_object_mut(), extra) {
            params.extend(extra);
        }
        self.server.request(method, params)
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        self.server.pending.diagnostics.lock().unwrap().remove(&self.path);
        self.server.open.borrow_mut().remove(&self.path);
        self.server.notify("textDocument/didClose", json!({ "textDocument": { "uri": self.uri } }));
    }
}

// What the editor asks.

pub(crate) struct Provider {
    document: Rc<Document>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Where the word before `offset` starts, and the word.
fn word_before(text: &Rope, offset: usize) -> (usize, String) {
    let len: usize = text.chars_at(offset).reversed().take_while(|c| is_word(*c)).map(char::len_utf8).sum();
    (offset - len, text.slice(offset - len..offset).to_string())
}

/// The items that match the word typed, best first: those it starts (in its case, then in any), then
/// those that hold its letters in order; then the server's own order.
fn rank(items: Vec<lsp::CompletionItem>, query: &str) -> Vec<lsp::CompletionItem> {
    let lower = query.to_lowercase();
    let holds = |key: &str| {
        let mut letters = key.chars();
        lower.chars().all(|wanted| letters.any(|c| c == wanted))
    };
    let mut ranked: Vec<_> = items
        .into_iter()
        .filter_map(|item| {
            let key = item.filter_text.as_deref().unwrap_or(&item.label);
            let score = if key.starts_with(query) {
                0
            } else if key.to_lowercase().starts_with(&lower) {
                1
            } else if holds(&key.to_lowercase()) {
                2
            } else {
                return None;
            };
            Some((score, item.sort_text.clone().unwrap_or_else(|| item.label.clone()), item))
        })
        .collect();
    ranked.sort_by(|a, b| (a.0, &a.1, a.2.label.len()).cmp(&(b.0, &b.1, b.2.label.len())));
    ranked.into_iter().take(MAX_COMPLETIONS).map(|(_, _, item)| item).collect()
}

impl CompletionProvider for Provider {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: lsp::CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<lsp::CompletionResponse>> {
        let none = || Task::ready(Ok(lsp::CompletionResponse::Array(vec![])));
        let (start, query) = word_before(text, offset);
        let before = text.slice(..start).chars().last().filter(|c| TRIGGERS.contains(c));
        // A word, a trigger character, or asked for (ctrl-space); anything else closes the menu.
        let context = match before {
            Some(c) if query.is_empty() => json!({ "triggerKind": 2, "triggerCharacter": c.to_string() }),
            _ if !query.is_empty() || trigger.trigger_kind == lsp::CompletionTriggerKind::INVOKED => json!({ "triggerKind": 1 }),
            _ => return none(),
        };
        let answer = self.document.ask("textDocument/completion", text, offset, json!({ "context": context }));
        let text = text.clone();
        cx.background_executor().spawn(async move {
            let items = match serde_json::from_value::<Option<lsp::CompletionResponse>>(answer.await?)? {
                Some(lsp::CompletionResponse::Array(items)) => items,
                Some(lsp::CompletionResponse::List(list)) => list.items,
                None => vec![],
            };
            let mut items = rank(items, &query);
            for item in &mut items {
                match &mut item.text_edit {
                    Some(lsp::CompletionTextEdit::Edit(edit)) => edit.range = from_lsp_range(&text, edit.range),
                    Some(lsp::CompletionTextEdit::InsertAndReplace(edit)) => {
                        edit.insert = from_lsp_range(&text, edit.insert);
                        edit.replace = from_lsp_range(&text, edit.replace);
                    }
                    None => {}
                }
            }
            Ok(lsp::CompletionResponse::Array(items))
        })
    }

    /// Every character typed asks: a word or a trigger gets an answer, anything else closes the menu
    /// instead of leaving it open on a word that ended.
    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        new_text.chars().count() == 1
    }
}

impl HoverProvider for Provider {
    fn hover(&self, text: &Rope, offset: usize, _window: &mut Window, cx: &mut App) -> Task<Result<Option<lsp::Hover>>> {
        let answer = self.document.ask("textDocument/hover", text, offset, Value::Null);
        let text = text.clone();
        cx.background_executor().spawn(async move {
            let Some(mut hover) = serde_json::from_value::<Option<lsp::Hover>>(answer.await?)? else {
                return Ok(None);
            };
            if hover_markdown(&hover).trim().is_empty() {
                return Ok(None);
            }
            hover.range = hover.range.map(|range| from_lsp_range(&text, range));
            Ok(Some(hover))
        })
    }
}

/// A hover's contents as markdown.
pub(crate) fn hover_markdown(hover: &lsp::Hover) -> String {
    let marked = |string: &lsp::MarkedString| match string {
        lsp::MarkedString::String(text) => text.clone(),
        lsp::MarkedString::LanguageString(code) => format!("```{}\n{}\n```", code.language, code.value),
    };
    match &hover.contents {
        lsp::HoverContents::Scalar(string) => marked(string),
        lsp::HoverContents::Array(strings) => strings.iter().map(marked).collect::<Vec<_>>().join("\n\n"),
        lsp::HoverContents::Markup(content) => content.value.clone(),
    }
}

impl DefinitionProvider for Provider {
    fn definitions(&self, text: &Rope, offset: usize, _window: &mut Window, cx: &mut App) -> Task<Result<Vec<lsp::LocationLink>>> {
        let answer = self.document.ask("textDocument/definition", text, offset, Value::Null);
        let (text, path) = (text.clone(), self.document.path.clone());
        cx.background_executor().spawn(async move {
            let links = match serde_json::from_value::<Option<lsp::GotoDefinitionResponse>>(answer.await?)? {
                Some(lsp::GotoDefinitionResponse::Scalar(location)) => vec![link(location)],
                Some(lsp::GotoDefinitionResponse::Array(locations)) => locations.into_iter().map(link).collect(),
                Some(lsp::GotoDefinitionResponse::Link(links)) => links,
                None => vec![],
            };
            // This document's positions in chars, for gpui-base to move to; another file's stay in
            // UTF-16, as the script that opens it counts them.
            Ok(links
                .into_iter()
                .map(|mut link| {
                    link.origin_selection_range = link.origin_selection_range.map(|range| from_lsp_range(&text, range));
                    if uri_path(link.target_uri.as_str()).as_deref() == Some(path.as_str()) {
                        link.target_range = from_lsp_range(&text, link.target_range);
                        link.target_selection_range = from_lsp_range(&text, link.target_selection_range);
                    }
                    link
                })
                .collect())
        })
    }
}

fn link(location: lsp::Location) -> lsp::LocationLink {
    lsp::LocationLink {
        origin_selection_range: None,
        target_uri: location.uri,
        target_range: location.range,
        target_selection_range: location.range,
    }
}

fn apply_diagnostics(state: &mut EditorState, document: &Document, params: lsp::PublishDiagnosticsParams, cx: &mut gpui::Context<EditorState>) {
    // For a text that has moved on, the next ones are coming.
    if params.version.is_some_and(|version| version != document.version.get()) || *document.synced.borrow() != *state.text() {
        return;
    }
    let text = state.text().clone();
    let Some(diagnostics) = state.diagnostics_mut() else { return };
    diagnostics.clear();
    diagnostics.extend(params.diagnostics.into_iter().map(|mut diagnostic| {
        diagnostic.range = from_lsp_range(&text, diagnostic.range);
        diagnostic
    }));
    cx.notify();
}

/// What keeps an editor's language features alive; dropped with the editor.
pub(crate) struct LspAttachment {
    _document: Rc<Document>,
    _change: Subscription,
    _diagnostics: Task<()>,
    pub(crate) overlay: Entity<EditorOverlay>,
}

/// Gives the editor of `file` a language server, if its language has one and the server runs.
pub(crate) fn attach(
    state: &Entity<EditorState>,
    file: &str,
    language: &str,
    diagnostic_colors: gpui_base::input::DiagnosticColors,
    cx: &mut App,
) -> Option<LspAttachment> {
    let language_id = language_id(language, file)?;
    let (document, diagnostics) = Document::open(file, language_id, state.read(cx).text())?;
    let provider = Rc::new(Provider { document: document.clone() });
    let session = Rc::new(overlay::Session::default());
    let (weak, path) = (state.downgrade(), document.path.clone());
    state.update(cx, |state, cx| {
        let lsp = state.lsp_mut();
        lsp.completion_provider = Some(provider.clone());
        lsp.hover_provider = Some(provider.clone());
        lsp.definition_provider = Some(provider.clone());
        // This file's definitions are gpui-base's to move to; another file's, the script's to open.
        lsp.show_document = Some(Rc::new(move |params, _window, cx| {
            let Some(file) = uri_path(params.uri.as_str()).filter(|file| *file != path) else {
                return false;
            };
            let at = params.selection.map(|range| range.start).unwrap_or_default();
            let weak = weak.clone();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |_, cx| cx.emit(InputEvent::OpenDocument { path: file, line: at.line, character: at.character }));
            });
            true
        }));
        overlay::install(state, session.clone(), provider.clone());
        state.refresh(cx);
    });
    let change = {
        let document = document.clone();
        cx.subscribe(state, move |state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                document.sync(state.read(cx).text());
            }
        })
    };
    let receive = {
        let (weak, document) = (state.downgrade(), document.clone());
        cx.spawn(async move |cx| {
            while let Ok(params) = diagnostics.recv().await {
                if weak.update(cx, |state, cx| apply_diagnostics(state, &document, params, cx)).is_err() {
                    break;
                }
            }
        })
    };
    let overlay = cx.new(|cx| EditorOverlay::new(state.clone(), session, provider, diagnostic_colors, cx));
    overlay::bind_keys(cx);
    Some(LspAttachment { _document: document, _change: change, _diagnostics: receive, overlay })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_round_trip_and_columns_count_utf16() {
        let path = "/a b/(app)/ñ.tsx";
        assert_eq!(uri_path(&file_uri(path)).as_deref(), Some(path));
        assert_eq!(uri_path("https://x"), None);
        let text = Rope::from("const 😀 = 1;\nx.y\n");
        let offset = "const 😀 ".len();
        assert_eq!(to_lsp(&text, offset), lsp::Position::new(0, 9));
        assert_eq!(from_lsp(&text, lsp::Position::new(0, 9)), lsp::Position::new(0, 8));
        assert_eq!(to_lsp(&text, text.len() - 1), lsp::Position::new(1, 3));
    }

    #[test]
    fn the_word_typed_ranks_what_starts_it_first() {
        let item = |label: &str, sort: &str| lsp::CompletionItem { label: label.into(), sort_text: Some(sort.into()), ..Default::default() };
        let items = vec![item("useMemo", "1"), item("Usage", "0"), item("user", "2"), item("other", "0"), item("fuse", "0")];
        let labels: Vec<_> = rank(items, "use").into_iter().map(|item| item.label).collect();
        assert_eq!(labels, ["useMemo", "user", "fuse", "Usage"]);
        assert_eq!(project_root(Path::new("/nowhere/at/all.ts")), PathBuf::from("/nowhere/at"));
        assert_eq!(language_id("", "a.tsx"), Some("typescriptreact"));
        assert_eq!(language_id("", "a.rs"), None);
    }
}
