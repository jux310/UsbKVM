//! The MCP protocol: JSON-RPC 2.0 messages, one per line, and when each tool call runs.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};

use serde_json::{Value, json};

use crate::tools::Server;

const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;

struct Session<W> {
    server: Server,
    out: Mutex<W>,
    calls: Mutex<Calls>,
}

#[derive(Default)]
struct Calls {
    /// Ids of the tool calls still to be answered; a cancelled one is taken out.
    open: Vec<Value>,
    /// The input call that is running.
    input: Option<Value>,
}

struct Call {
    id: Value,
    tool: String,
    arguments: Value,
}

/// Answers the messages of `input` until it ends.
pub fn serve(mut input: impl BufRead, output: impl Write + Send + 'static, server: Server) {
    let session = Arc::new(Session { server, out: Mutex::new(output), calls: Mutex::default() });
    let (inputs, queue) = mpsc::channel();
    let worker = session.clone();
    std::thread::spawn(move || worker.run_inputs(queue));

    let mut line = Vec::new();
    loop {
        line.clear();
        match input.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        match serde_json::from_slice(&line) {
            // A batch, which 2025-03-26 still has: each answer goes on its own line.
            Ok(Value::Array(messages)) if !messages.is_empty() => messages.into_iter().for_each(|message| session.handle(message, &inputs)),
            Ok(message) => session.handle(message, &inputs),
            Err(e) => session.fail(&Value::Null, PARSE_ERROR, format!("parse error: {e}")),
        }
    }
}

impl<W: Write + Send + 'static> Session<W> {
    fn handle(self: &Arc<Self>, message: Value, inputs: &mpsc::Sender<Call>) {
        let Value::Object(mut message) = message else {
            return self.fail(&Value::Null, INVALID_REQUEST, "a message must be a JSON object".into());
        };
        let id = message.remove("id");
        let Some(Value::String(method)) = message.remove("method") else {
            // Not the answer to a request, as this server sends none.
            if !message.contains_key("result") && !message.contains_key("error") {
                self.fail(&id.unwrap_or_default(), INVALID_REQUEST, "the message has no method".into());
            }
            return;
        };
        let mut params = message.remove("params").unwrap_or_default();
        let Some(id) = id else {
            if method == "notifications/cancelled" {
                self.cancel(&params["requestId"]);
            }
            return;
        };
        match method.as_str() {
            "initialize" => {
                let version = PROTOCOL_VERSIONS.iter().find(|v| params["protocolVersion"] == **v).unwrap_or(&PROTOCOL_VERSIONS[0]);
                self.reply(
                    &id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": "usbkvm", "version": env!("CARGO_PKG_VERSION")},
                        "instructions": self.server.instructions(),
                    }),
                );
            }
            "ping" => self.reply(&id, json!({})),
            "tools/list" => self.reply(&id, json!({"tools": self.server.list()})),
            "tools/call" => {
                let tool = params["name"].as_str().unwrap_or_default().to_owned();
                let mut arguments = params.get_mut("arguments").map(Value::take).unwrap_or_default();
                self.server.name_frame(&tool, &mut arguments);
                self.calls().open.push(id.clone());
                let call = Call { id, tool, arguments };
                if self.server.is_input(&call.tool) {
                    let _ = inputs.send(call);
                } else {
                    // A wait takes seconds: the other requests go on meanwhile.
                    let session = self.clone();
                    std::thread::spawn(move || session.run(call));
                }
            }
            _ => self.fail(&id, METHOD_NOT_FOUND, format!("method not found: {method}")),
        }
    }

    /// Runs the tools that change something one at a time, in the order they were sent: a
    /// client may send the calls of one turn together, and Enter must not overtake the text.
    fn run_inputs(&self, queue: mpsc::Receiver<Call>) {
        for call in queue {
            {
                let mut calls = self.calls();
                if !calls.open.contains(&call.id) {
                    continue;
                }
                calls.input = Some(call.id.clone());
                self.server.start_input();
            }
            self.run(call);
            self.calls().input = None;
        }
    }

    fn run(&self, call: Call) {
        let result = self.server.call(&call.tool, &call.arguments);
        let mut calls = self.calls();
        let Some(open) = calls.open.iter().position(|id| *id == call.id) else { return };
        calls.open.remove(open);
        drop(calls);
        match result {
            Ok(answer) => {
                self.server.seen(&answer);
                self.reply(&call.id, answer.result);
            }
            Err((code, text)) => self.fail(&call.id, code, text),
        }
    }

    /// The client no longer wants the answer. An input call that waits for its turn never
    /// runs, and the one that is running stops.
    fn cancel(&self, id: &Value) {
        let mut calls = self.calls();
        let Some(open) = calls.open.iter().position(|open| open == id) else { return };
        calls.open.remove(open);
        if calls.input.as_ref() == Some(id) {
            self.server.stop_input();
        }
    }

    fn calls(&self) -> MutexGuard<'_, Calls> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn reply(&self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn fail(&self, id: &Value, code: i64, text: String) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}}));
    }

    fn send(&self, message: Value) {
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(out, "{message}");
        let _ = out.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, PipeReader, PipeWriter, pipe};

    use super::*;
    use crate::fake::{DEADLINE, FakeDaemon, Reply, Seen, executed};

    /// The client's end of a session.
    struct Client {
        input: PipeWriter,
        answers: mpsc::Receiver<Value>,
    }

    impl Client {
        fn new(server: Server) -> Self {
            let (requests, input) = pipe().unwrap();
            let (answers, output) = pipe().unwrap();
            std::thread::spawn(move || serve(BufReader::new(requests), output, server));
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || read_answers(answers, tx));
            Client { input, answers: rx }
        }

        fn line(&mut self, line: &[u8]) {
            self.input.write_all(&[line, b"\n"].concat()).unwrap();
        }

        fn call(&mut self, id: i64, tool: &str, arguments: Value) {
            self.line(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}).to_string().as_bytes());
        }

        fn cancel(&mut self, id: i64) {
            self.line(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}}).to_string().as_bytes());
        }

        fn answer(&self) -> Value {
            self.answers.recv_timeout(DEADLINE).expect("no answer")
        }
    }

    fn read_answers(answers: PipeReader, tx: mpsc::Sender<Value>) {
        for line in BufReader::new(answers).lines() {
            let _ = tx.send(serde_json::from_str(&line.unwrap()).unwrap());
        }
    }

    fn typed(seen: Seen) -> Value {
        let Seen::Request(line, body) = seen else { panic!("{seen:?}") };
        assert_eq!(line, "POST /api/agent/v1/actions");
        body["actions"][0].clone()
    }

    #[test]
    fn input_calls_sent_together_run_in_order() {
        let daemon = FakeDaemon::start(|_, _| executed());
        let mut client = Client::new(daemon.server());
        for i in 0..40 {
            client.call(i, "type_text", json!({"text": i.to_string(), "screenshot": "none"}));
        }
        for i in 0..40 {
            assert_eq!(typed(daemon.next())["text"], i.to_string());
            assert_eq!(client.answer()["id"], i);
        }
    }

    #[test]
    fn a_wait_does_not_hold_up_input() {
        let daemon = FakeDaemon::start(|line, _| if line.starts_with("GET /api/agent/v1/wait") { None } else { executed() });
        let mut client = Client::new(daemon.server());
        client.call(1, "wait_for_change", json!({}));
        assert!(matches!(daemon.next(), Seen::Request(line, _) if line.starts_with("GET ")));
        client.call(2, "key", json!({"keys": "a", "screenshot": "none"}));
        assert_eq!(client.answer()["id"], 2);
    }

    #[test]
    fn cancelling_stops_the_running_input_and_drops_the_queued_one() {
        let daemon = FakeDaemon::start(|_, body| if body["actions"][0]["text"] == "running" { None } else { executed() });
        let mut client = Client::new(daemon.server());
        client.call(1, "type_text", json!({"text": "running", "screenshot": "none"}));
        assert_eq!(typed(daemon.next())["text"], "running");
        client.call(2, "type_text", json!({"text": "queued", "screenshot": "none"}));
        client.cancel(2);
        client.cancel(1);
        // The daemon stops a batch when its client leaves.
        assert_eq!(daemon.next(), Seen::Left);
        // The next call works, and is the only one answered. One that ended is not cancelled.
        client.call(3, "type_text", json!({"text": "next", "screenshot": "none"}));
        assert_eq!(client.answer()["id"], 3);
        client.cancel(3);
        client.call(4, "type_text", json!({"text": "last", "screenshot": "none"}));
        assert_eq!(client.answer()["id"], 4);
        assert_eq!(daemon.rest().into_iter().map(|seen| typed(seen)["text"].clone()).collect::<Vec<_>>(), ["next", "last"]);
    }

    #[test]
    fn coordinates_are_of_the_image_the_client_had_when_it_sent_them() {
        let screen = (1920, 1080);
        let (end_text, text_ends) = mpsc::channel();
        let text_ends = Mutex::new(text_ends);
        let daemon = FakeDaemon::start(move |line, body| {
            if line.starts_with("POST") {
                if body["actions"][0]["type"] == "text" {
                    text_ends.lock().unwrap().recv_timeout(DEADLINE).unwrap();
                }
                executed()
            } else if line.contains("region=") {
                Reply::screenshot(screen, [0, 0, 600, 300], (600, 300))
            } else {
                Reply::screenshot(screen, [0, 0, 1920, 1080], (1280, 720))
            }
        });
        let mut client = Client::new(daemon.server());
        client.call(1, "screenshot", json!({}));
        client.answer();
        daemon.next();
        // The click waits behind the text, so the zoom sent after it is answered before it runs.
        client.call(2, "type_text", json!({"text": "a", "screenshot": "none"}));
        client.call(3, "click", json!({"x": 300, "y": 200, "screenshot": "none"}));
        client.call(4, "zoom", json!({"x": 0, "y": 0, "width": 400, "height": 200}));
        assert_eq!(client.answer()["id"], 4);
        end_text.send(()).unwrap();
        assert_eq!([2, 3].map(|_| client.answer()["id"].clone()), [2, 3]);
        // The text and the zoom, in either order.
        daemon.next();
        daemon.next();
        let click = typed(daemon.next());
        assert_eq!((&click["x"], &click["y"]), (&json!(450.0), &json!(300.0)));
        // From now on, the zoom is the default.
        client.call(5, "click", json!({"x": 300, "y": 200, "screenshot": "none"}));
        client.answer();
        let click = typed(daemon.next());
        assert_eq!((&click["x"], &click["y"]), (&json!(300.0), &json!(200.0)));
    }

    #[test]
    fn malformed_messages_get_an_error_and_the_session_goes_on() {
        let daemon = FakeDaemon::start(|_, _| None);
        let mut client = Client::new(daemon.server());
        for (line, id, code) in [
            (&b"{\"a\":\"\xff\"}"[..], Value::Null, PARSE_ERROR),
            (b"{\"id\":1,", Value::Null, PARSE_ERROR),
            (b"7", Value::Null, INVALID_REQUEST),
            (b"[]", Value::Null, INVALID_REQUEST),
            (b"{\"jsonrpc\":\"2.0\",\"id\":5}", json!(5), INVALID_REQUEST),
            (b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"nope\"}", json!(6), METHOD_NOT_FOUND),
            (b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\"}", json!(7), -32602),
        ] {
            client.line(line);
            let answer = client.answer();
            assert_eq!((&answer["id"], &answer["error"]["code"]), (&id, &json!(code)), "{answer}");
        }
        // Not answered: blank lines, notifications and answers.
        client.line(b"");
        client.line(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}");
        client.line(b"{\"jsonrpc\":\"2.0\",\"id\":8,\"result\":{}}");
        // A batch.
        client.line(br#"[{"jsonrpc":"2.0","id":"a","method":"ping"},{"jsonrpc":"2.0","method":"x"},{"jsonrpc":"2.0","id":"b","method":"ping"}]"#);
        assert_eq!(client.answer(), json!({"jsonrpc": "2.0", "id": "a", "result": {}}));
        assert_eq!(client.answer(), json!({"jsonrpc": "2.0", "id": "b", "result": {}}));
    }

    #[test]
    fn initialize_takes_the_version_of_the_client_when_it_is_known() {
        let daemon = FakeDaemon::start(|_, _| None);
        let mut client = Client::new(daemon.server());
        for (asked, version) in [("2024-11-05", "2024-11-05"), ("2099-01-01", "2025-06-18")] {
            client.line(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": asked}}).to_string().as_bytes());
            assert_eq!(client.answer()["result"]["protocolVersion"], version);
        }
    }
}
