//! A stand-in for the UsbKVM daemon, for the tests: answers each request with a closure and
//! reports what arrived.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use crate::api::{Client, Settings};
use crate::tools::Server;

/// A test that waits longer than this has failed.
pub const DEADLINE: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq)]
pub enum Seen {
    /// Method and path with the query, and the JSON body (null without one).
    Request(String, Value),
    /// The client closed the connection while its request had no answer yet.
    Left,
}

pub struct Reply {
    headers: String,
    body: Vec<u8>,
}

impl Reply {
    pub fn json(body: Value) -> Option<Self> {
        Some(Reply { headers: String::new(), body: body.to_string().into_bytes() })
    }

    /// A screenshot of `region` as an image of `width` x `height`.
    pub fn screenshot(screen: (i64, i64), region: [i64; 4], (width, height): (i64, i64)) -> Option<Self> {
        let region = region.map(|v| v.to_string()).join(",");
        let headers = format!(
            "X-Screen-Size: {}x{}\r\nX-Region: {region}\r\nX-Image-Size: {width}x{height}\r\nX-Frame-Seq: 7\r\nX-Instance: i\r\nX-Display-Enabled: 1\r\n",
            screen.0, screen.1
        );
        Some(Reply { headers, body: b"image".to_vec() })
    }
}

pub struct FakeDaemon {
    url: String,
    seen: mpsc::Receiver<Seen>,
}

impl FakeDaemon {
    /// `answer` gets each request line and body; `None` leaves the request without an answer.
    pub fn start(answer: impl Fn(&str, &Value) -> Option<Reply> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, seen) = mpsc::channel();
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (tx, answer) = (tx.clone(), answer.clone());
                std::thread::spawn(move || connection(stream.unwrap(), &*answer, &tx));
            }
        });
        FakeDaemon { url, seen }
    }

    pub fn next(&self) -> Seen {
        self.seen.recv_timeout(DEADLINE).expect("nothing arrived at the daemon")
    }

    /// What arrived so far and was not taken with [`next`](Self::next).
    pub fn rest(&self) -> Vec<Seen> {
        self.seen.try_iter().collect()
    }

    /// The tools of an MCP server for this daemon.
    pub fn server(&self) -> Server {
        Server::new(Client::new(Settings { url: self.url.clone(), insecure: false, password: None, max_width: 1280 }), false)
    }
}

fn connection(stream: TcpStream, answer: &dyn Fn(&str, &Value) -> Option<Reply>, seen: &mpsc::Sender<Seen>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if reader.read_line(&mut head).unwrap_or(0) == 0 {
                return;
            }
        }
        let (line, headers) = head.split_once("\r\n").unwrap();
        let length = headers.lines().filter_map(|h| h.split_once(':')).find(|(name, _)| name.eq_ignore_ascii_case("content-length"));
        let mut body = vec![0; length.map_or(0, |(_, value)| value.trim().parse().unwrap())];
        reader.read_exact(&mut body).unwrap();
        let line = line.trim_end_matches(" HTTP/1.1");
        let body = if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap() };
        let _ = seen.send(Seen::Request(line.to_owned(), body.clone()));
        match answer(line, &body) {
            Some(reply) => {
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{}\r\n", reply.body.len(), reply.headers);
                stream.write_all(&[head.as_bytes(), &reply.body].concat()).unwrap();
            }
            None => {
                let _ = reader.read(&mut [0]);
                let _ = seen.send(Seen::Left);
                return;
            }
        }
    }
}

/// The answer to a batch without `screenshot_after`.
pub fn executed() -> Option<Reply> {
    Reply::json(json!({"executed": 1, "seq_before": 7, "seq": 7, "changed_rects": [], "display_enabled": true}))
}
