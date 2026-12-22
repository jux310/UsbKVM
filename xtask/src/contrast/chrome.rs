//! Headless Chrome over the DevTools protocol on a pipe (`--remote-debugging-pipe`: commands
//! on fd 3, answers and events on fd 4, each message JSON ended by a NUL byte).

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::prelude::*;
use serde_json::{Value, json};

struct Pipe {
    commands: File,
    answers: BufReader<File>,
    next_id: u64,
}

pub struct Browser {
    child: Child,
    pipe: RefCell<Pipe>,
    profile: PathBuf,
}

/// A tab in a browser context of its own (fresh storage), with a viewport.
pub struct Page<'a> {
    browser: &'a Browser,
    context: String,
    target: String,
    session: String,
}

fn find_chrome() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("CHROME") {
        return Ok(path.into());
    }
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];
    candidates.iter().map(PathBuf::from).find(|p| p.is_file()).ok_or_else(|| "Chrome not found: set CHROME to its executable".into())
}

/// A pipe as (read end, write end), both at fd 100 or above so they survive the dup2 to 3 and 4.
fn pipe() -> Result<(i32, i32), String> {
    let mut fds = [0; 2];
    // SAFETY: two ints for pipe(2).
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let high = |fd: i32| -> i32 {
        // SAFETY: a valid descriptor; the copy is close-on-exec, the original is closed.
        unsafe {
            let moved = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 100);
            libc::close(fd);
            moved
        }
    };
    Ok((high(fds[0]), high(fds[1])))
}

impl Browser {
    pub fn launch() -> Result<Browser, String> {
        let chrome = find_chrome()?;
        let profile = std::env::temp_dir().join(format!("usbkvm-contrast-chrome-{}", std::process::id()));
        let (command_read, command_write) = pipe()?;
        let (answer_read, answer_write) = pipe()?;
        let mut command = Command::new(&chrome);
        command
            .args(["--headless", "--remote-debugging-pipe", "--no-first-run", "--no-default-browser-check", "--hide-scrollbars", "--mute-audio"])
            // WebRTC within a page by plain addresses: a random .local name is looked up by
            // multicast, which macOS keeps from a program without the Local Network permission.
            .arg("--disable-features=WebRtcHideLocalIpsWithMdns")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(command_read, 3) < 0 || libc::dup2(answer_write, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(|e| format!("{}: {e}", chrome.display()))?;
        // SAFETY: the parent's ends, owned from here on; the child's ends are closed here.
        let (commands, answers) = unsafe {
            libc::close(command_read);
            libc::close(answer_write);
            (File::from_raw_fd(command_write), File::from_raw_fd(answer_read))
        };
        Ok(Browser { child, pipe: RefCell::new(Pipe { commands, answers: BufReader::new(answers), next_id: 1 }), profile })
    }

    /// Sends a command (to a session's target when given) and returns its result; events
    /// in between are skipped.
    fn call(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, String> {
        let mut pipe = self.pipe.borrow_mut();
        let id = pipe.next_id;
        pipe.next_id += 1;
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let mut bytes = message.to_string().into_bytes();
        bytes.push(0);
        pipe.commands.write_all(&bytes).map_err(|e| format!("Chrome pipe: {e}"))?;
        loop {
            let mut answer = Vec::new();
            if pipe.answers.read_until(0, &mut answer).map_err(|e| format!("Chrome pipe: {e}"))? == 0 {
                return Err("Chrome closed the pipe".into());
            }
            answer.pop();
            let answer: Value = serde_json::from_slice(&answer).map_err(|e| format!("Chrome sent invalid JSON: {e}"))?;
            if answer.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = answer.get("error") {
                    return Err(format!("{method}: {error}"));
                }
                return Ok(answer.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    pub fn new_page(&self, size: (u32, u32), phone: bool, theme: &str) -> Result<Page<'_>, String> {
        let context = self.call("Target.createBrowserContext", json!({}), None)?["browserContextId"].as_str().unwrap_or_default().to_owned();
        let target = self.call("Target.createTarget", json!({"url": "about:blank", "browserContextId": context}), None)?["targetId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let session =
            self.call("Target.attachToTarget", json!({"targetId": target, "flatten": true}), None)?["sessionId"].as_str().unwrap_or_default().to_owned();
        let page = Page { browser: self, context, target, session };
        page.resize(size, phone)?;
        page.call("Emulation.setEmulatedMedia", json!({"features": [{"name": "prefers-color-scheme", "value": theme}]}))?;
        if phone {
            page.call("Emulation.setTouchEmulationEnabled", json!({"enabled": true, "maxTouchPoints": 5}))?;
        }
        Ok(page)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.call("Browser.close", json!({}), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

impl Page<'_> {
    pub fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.browser.call(method, params, Some(&self.session))
    }

    pub fn navigate(&self, url: &str) -> Result<(), String> {
        self.call("Page.navigate", json!({"url": url})).map(|_| ())
    }

    pub fn resize(&self, (width, height): (u32, u32), phone: bool) -> Result<(), String> {
        self.call("Emulation.setDeviceMetricsOverride", json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": phone})).map(|_| ())
    }

    /// The value of an expression evaluated in the page (promises awaited).
    pub fn evaluate(&self, expression: &str) -> Result<Value, String> {
        let result = self.call("Runtime.evaluate", json!({"expression": expression, "returnByValue": true, "awaitPromise": true}))?;
        if let Some(exception) = result.get("exceptionDetails") {
            return Err(format!("{expression}: {exception}"));
        }
        Ok(result["result"].get("value").cloned().unwrap_or(Value::Null))
    }

    /// Waits until `condition` is true in the page.
    pub fn wait_for(&self, condition: &str, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            // Errors while the page loads (no document yet) count as not yet.
            if self.evaluate(condition).ok() == Some(Value::Bool(true)) {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!("timed out waiting for {condition}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn screenshot(&self, path: &Path) -> Result<(), String> {
        let result = self.call("Page.captureScreenshot", json!({"format": "png"}))?;
        let data = result["data"].as_str().ok_or("Chrome returned no screenshot")?;
        let png = BASE64_STANDARD.decode(data).map_err(|e| e.to_string())?;
        std::fs::write(path, png).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Runs `script` in every page loaded in this tab from now on, before its own scripts.
    pub fn run_first(&self, script: &str) -> Result<(), String> {
        self.call("Page.enable", json!({}))?;
        self.call("Page.addScriptToEvaluateOnNewDocument", json!({"source": script})).map(|_| ())
    }

    /// Hides this tab behind a new one of the same window.
    pub fn hide(&self) -> Result<(), String> {
        let other = self.browser.call("Target.createTarget", json!({"url": "about:blank", "browserContextId": self.context}), None)?;
        self.browser.call("Target.activateTarget", json!({"targetId": other["targetId"]}), None)?;
        self.wait_for("document.hidden", Duration::from_secs(5))
    }

    pub fn show(&self) -> Result<(), String> {
        self.browser.call("Target.activateTarget", json!({"targetId": self.target}), None)?;
        self.wait_for("!document.hidden", Duration::from_secs(5))
    }

    pub fn close(self) {
        let _ = self.browser.call("Target.closeTarget", json!({"targetId": self.target}), None);
        let _ = self.browser.call("Target.disposeBrowserContext", json!({"browserContextId": self.context}), None);
    }
}
