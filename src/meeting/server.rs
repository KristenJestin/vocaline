//! The engine of a meeting: `crispasr --server`, loaded once for the length of the meeting and
//! asked for one piece at a time over HTTP on 127.0.0.1 (#65 measured it cheaper than a process
//! per piece). Behind a trait, so the meeting is tested with a fake.

use crate::audio::SAMPLE_RATE;
use crate::config::{Backend, EngineConfig};
use serde::Deserialize;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The threads of the engine: #65 measured a meeting at 4, which a laptop has.
const THREADS: u32 = 4;
/// How long the model may take to load.
const LOADING: Duration = Duration::from_secs(300);
/// How long a piece may take to be answered: a piece is 11 s at most, which a busy laptop decodes
/// in well under this. An engine that has not answered by then is stuck, and started again.
const ANSWER: Duration = Duration::from_secs(120);
/// How long the engine may take to say whether it is loaded.
const HEALTH: Duration = Duration::from_secs(5);
/// Lines of the engine's diagnostics kept to explain a failure.
const KEPT_DIAGNOSTICS: usize = 5;

pub trait Transcriber: Send + Sync {
    /// Whether what the engine needs is there, asked before a meeting starts.
    fn check(&self) -> Result<(), String> {
        Ok(())
    }

    /// Loads the model; it stays loaded until the server is dropped.
    fn start(&self) -> io::Result<Box<dyn Server>>;
}

pub trait Server: Send {
    /// The text of a piece of 16 kHz mono sound, with the time of each word.
    fn transcribe(&mut self, pcm: &[i16]) -> io::Result<Heard>;
}

/// What the engine heard in a piece.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Heard {
    pub text: String,
    /// Its words in order, as the engine wrote them; joined by a space they give `text`.
    pub words: Vec<Word>,
}

/// A word, and when it was said: milliseconds from the start of its piece.
#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub text: String,
    pub start: i64,
    pub end: i64,
}

/// The engine of the configuration, on the backend the meeting is given.
pub struct CrispServer {
    engine: EngineConfig,
    backend: Backend,
}

impl CrispServer {
    pub fn new(engine: EngineConfig, backend: Backend) -> CrispServer {
        CrispServer { engine, backend }
    }

    fn command(&self, port: u16) -> Command {
        let mut command = Command::new(&self.engine.command);
        command
            .arg("--server")
            .arg("-m")
            .arg(&self.engine.model)
            .args(["-l", &self.engine.language])
            .args(["-t", &THREADS.to_string()])
            .args(["--gpu-backend", self.backend.name()])
            .args(["--host", "127.0.0.1", "--port", &port.to_string()]);
        if self.backend == Backend::Cpu {
            // Not even a CUDA context: the GPU is the dictation's.
            command
                .env("CUDA_VISIBLE_DEVICES", "")
                .env("OMP_NUM_THREADS", THREADS.to_string());
        }
        command
    }
}

impl Transcriber for CrispServer {
    fn check(&self) -> Result<(), String> {
        let model = &self.engine.model;
        match std::fs::metadata(model) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(format!(
                "the model file {} is missing: `vocaline setup` fetches it",
                model.display()
            )),
            Err(e) => Err(format!("the model file {}: {e}", model.display())),
        }
    }

    fn start(&self) -> io::Result<Box<dyn Server>> {
        let port = free_port()?;
        let mut command = self.command(port);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // SAFETY: only system calls between the fork and the exec, no allocation, no lock.
        unsafe {
            command.pre_exec(|| {
                // The model is unloaded with the daemon, even one killed: never left in memory.
                rustix::process::set_parent_process_death_signal(Some(
                    rustix::process::Signal::KILL,
                ))?;
                // A meeting falls behind on a busy machine rather than slowing what is used.
                rustix::process::setpriority_process(None, 19)?;
                Ok(())
            });
        }
        let mut child = command.spawn().map_err(|e| {
            io::Error::new(e.kind(), format!("{}: {e}", self.engine.command.display()))
        })?;
        let stderr = child.stderr.take().expect("piped");
        let diagnostics = Arc::new(Mutex::new(VecDeque::new()));
        let kept = Arc::clone(&diagnostics);
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut kept = kept.lock().unwrap();
                kept.push_back(line);
                if kept.len() > KEPT_DIAGNOSTICS {
                    kept.pop_front();
                }
            }
        });
        let mut server = Running {
            child,
            port,
            diagnostics,
        };
        server.wait_loaded()?;
        Ok(Box::new(server))
    }
}

/// A port nobody uses now. Another program could take it before the engine does: the engine
/// then fails to start, and is started again.
fn free_port() -> io::Result<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

struct Running {
    child: Child,
    port: u16,
    diagnostics: Arc<Mutex<VecDeque<String>>>,
}

impl Running {
    fn wait_loaded(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + LOADING;
        loop {
            if let Ok((200, _)) = request(self.port, "GET", "/health", "", &[], HEALTH) {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait()? {
                return Err(self.failed(&format!("stopped ({status})")));
            }
            if Instant::now() > deadline {
                return Err(self.failed("did not load its model in time"));
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    fn failed(&self, what: &str) -> io::Error {
        let kept = self.diagnostics.lock().unwrap();
        let last: Vec<&str> = kept.iter().map(String::as_str).collect();
        io::Error::other(format!("the engine {what}: {}", last.join(" | ")))
    }
}

impl Server for Running {
    fn transcribe(&mut self, pcm: &[i16]) -> io::Result<Heard> {
        let (content_type, body) = form(pcm);
        match request(
            self.port,
            "POST",
            "/inference",
            &content_type,
            &body,
            ANSWER,
        )? {
            (200, body) => text_of(&body),
            (status, body) => Err(io::Error::other(format!(
                "the engine answered {status}: {}",
                String::from_utf8_lossy(&body)
            ))),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Deserialize)]
struct Answer {
    text: String,
    #[serde(default)]
    segments: Vec<Segment>,
}

#[derive(Deserialize)]
struct Segment {
    #[serde(default)]
    tokens: Vec<Token>,
}

/// A piece of a word, times in milliseconds from the start of the piece; one that begins with
/// a space begins a word.
#[derive(Deserialize)]
struct Token {
    text: String,
    t0: i64,
    t1: i64,
}

fn text_of(body: &[u8]) -> io::Result<Heard> {
    let answer: Answer = serde_json::from_slice(body).map_err(|e| {
        // Never the answer itself, nor a value of it as serde quotes them: it holds what was
        // said, and errors go to the log.
        io::Error::other(format!(
            "the engine's answer is not understood ({:?} error at column {} of {} bytes)",
            e.classify(),
            e.column(),
            body.len()
        ))
    })?;
    let mut words: Vec<Word> = Vec::new();
    for token in answer.segments.iter().flat_map(|s| &s.tokens) {
        match words.last_mut() {
            Some(word) if !token.text.starts_with(' ') => {
                word.text.push_str(&token.text);
                word.end = token.t1;
            }
            _ => words.push(Word {
                text: token.text.trim().to_string(),
                start: token.t0,
                end: token.t1,
            }),
        }
    }
    words.retain(|word| !word.text.is_empty());
    Ok(Heard {
        text: answer.text.trim().to_string(),
        words,
    })
}

const BOUNDARY: &str = "vocaline-piece-boundary";

/// The form of a request to `/inference`: the piece as a WAV file, its text and the time of its
/// words asked as JSON.
fn form(pcm: &[i16]) -> (String, Vec<u8>) {
    let mut body = Vec::new();
    body.extend(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\n\
             verbose_json\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"piece.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(wav(pcm));
    body.extend(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={BOUNDARY}"), body)
}

fn wav(pcm: &[i16]) -> Vec<u8> {
    let data = (pcm.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data as usize);
    wav.extend(b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(SAMPLE_RATE.to_le_bytes());
    wav.extend((SAMPLE_RATE * 2).to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data.to_le_bytes());
    wav.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    wav
}

/// One HTTP/1.1 request to the engine, which closes the connection after its answer: the status
/// and the body. An engine silent for `timeout` is an error (`TimedOut` or `WouldBlock`).
fn request(
    port: u16,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    if !content_type.is_empty() {
        head.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer)?;
    parse_answer(&answer)
}

fn parse_answer(answer: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let bad = || io::Error::other("the engine's answer is not HTTP");
    let end = answer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(bad)?;
    let head = std::str::from_utf8(&answer[..end]).map_err(|_| bad())?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(bad)?;
    let body = &answer[end + 4..];
    let chunked = head.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.starts_with("transfer-encoding:") && line.contains("chunked")
    });
    let body = if chunked {
        unchunk(body).ok_or_else(bad)?
    } else {
        body.to_vec()
    };
    Ok((status, body))
}

fn unchunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = body.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&body[..line]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        body = &body[line + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(server: &CrispServer, port: u16) -> String {
        let command = server.command(port);
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        args.join(" ")
    }

    fn config() -> EngineConfig {
        EngineConfig {
            command: "/opt/crispasr".into(),
            model: "/models/p.gguf".into(),
            ..EngineConfig::default()
        }
    }

    #[test]
    fn the_engine_of_a_meeting_is_a_server_on_the_cpu_with_four_threads() {
        let server = CrispServer::new(config(), Backend::Cpu);
        let command = server.command(18_799);
        assert_eq!(command.get_program(), "/opt/crispasr");
        let joined = args(&server, 18_799);
        for expected in [
            "--server",
            "-m /models/p.gguf",
            "-l fr",
            "-t 4",
            "--gpu-backend cpu",
            "--host 127.0.0.1 --port 18799",
        ] {
            assert!(joined.contains(expected), "{expected} missing: {joined}");
        }
        let envs: Vec<_> = command
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.and_then(|v| v.to_str())))
            .collect();
        assert!(
            envs.contains(&("CUDA_VISIBLE_DEVICES", Some(""))),
            "{envs:?}"
        );
        assert!(envs.contains(&("OMP_NUM_THREADS", Some("4"))), "{envs:?}");
    }

    #[test]
    fn the_configuration_can_put_the_engine_of_a_meeting_on_the_gpu() {
        let server = CrispServer::new(config(), Backend::Cuda);
        assert!(args(&server, 1).contains("--gpu-backend cuda"));
        assert_eq!(server.command(1).get_envs().count(), 0);
    }

    #[test]
    fn a_missing_model_is_told_before_a_meeting_starts() {
        let server = CrispServer::new(config(), Backend::Cpu);
        let error = server.check().unwrap_err();
        assert!(error.contains("vocaline setup"), "{error}");
    }

    /// An engine that answers one request with `answer`, and gives what it was sent.
    fn one_answer(answer: &'static [u8]) -> (u16, thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut asked = Vec::new();
            let mut buf = [0; 65_536];
            // The whole request: its head, then as many bytes as it said.
            loop {
                let n = stream.read(&mut buf).unwrap();
                asked.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&asked).into_owned();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length: usize = text
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: "))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    if asked.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            stream.write_all(answer).unwrap();
            asked
        });
        (port, asked)
    }

    #[test]
    fn a_piece_is_posted_as_a_wav_and_its_text_read_from_the_json() {
        let (port, asked) = one_answer(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 31\r\n\r\n\
              {\"text\":\" Bonjour \\u00e0 tous.\"}",
        );
        let (content_type, body) = form(&[1, 2, 3]);
        let (status, answer) =
            request(port, "POST", "/inference", &content_type, &body, ANSWER).unwrap();
        assert_eq!(status, 200);
        assert_eq!(text_of(&answer).unwrap().text, "Bonjour à tous.");
        let asked = String::from_utf8_lossy(&asked.join().unwrap()).into_owned();
        assert!(asked.starts_with("POST /inference HTTP/1.1\r\n"), "{asked}");
        assert!(
            asked.contains("name=\"response_format\"\r\n\r\nverbose_json"),
            "{asked}"
        );
        assert!(asked.contains("RIFF"), "{asked}");
    }

    #[test]
    fn a_chunked_answer_is_put_back_together() {
        let (status, body) =
            parse_answer(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"te\r\n8\r\nxt\":\"a\"}\r\n0\r\n\r\n")
                .unwrap();
        assert_eq!(status, 200);
        assert_eq!(text_of(&body).unwrap().text, "a");
    }

    #[test]
    fn an_engine_that_refuses_a_piece_says_why() {
        let (port, _) =
            one_answer(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 9\r\n\r\nloading..");
        let (status, body) = request(port, "GET", "/health", "", &[], HEALTH).unwrap();
        assert_eq!((status, &body[..]), (503, &b"loading.."[..]));
    }

    #[test]
    fn an_engine_that_never_answers_is_given_up_after_its_time() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        // It takes the request, and says nothing.
        let held = thread::spawn(move || listener.accept().unwrap());
        let started = Instant::now();
        let error =
            request(port, "GET", "/health", "", &[], Duration::from_millis(100)).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(held.join());
    }

    #[test]
    fn an_answer_that_is_not_understood_is_an_error_without_what_was_said() {
        for body in [
            r#"{"text":"zebrafish"#,
            r#"{"text":"ok","segments":"zebrafish"}"#,
        ] {
            let error = text_of(body.as_bytes()).unwrap_err().to_string();
            assert!(error.contains("not understood"), "{error}");
            assert!(!error.contains("zebrafish"), "{error}");
        }
    }

    #[test]
    fn the_engine_gives_the_time_of_each_word() {
        // As crispasr 0.8.61 answers `verbose_json`: words in pieces, a space begins a word.
        let body = r#"{"backend":"parakeet","duration":2,"text":"relancé lundi, mais","segments":[
            {"t0":160,"t1":1400,"text":"relancé lundi, mais","tokens":[
                {"text":" rel","t0":160,"t1":320},{"text":"an","t0":320,"t1":400},
                {"text":"cé","t0":400,"t1":560},{"text":" l","t0":640,"t1":800},
                {"text":"undi","t0":800,"t1":1120},{"text":",","t0":1120,"t1":1200},
                {"text":" mais","t0":1200,"t1":1360}]}]}"#
            .as_bytes();
        let heard = text_of(body).unwrap();
        assert_eq!(heard.text, "relancé lundi, mais");
        let words: Vec<(&str, i64, i64)> = heard
            .words
            .iter()
            .map(|w| (w.text.as_str(), w.start, w.end))
            .collect();
        assert_eq!(
            words,
            [
                ("relancé", 160, 560),
                ("lundi,", 640, 1200),
                ("mais", 1200, 1360)
            ]
        );
    }

    #[test]
    fn a_piece_is_a_16_khz_mono_wav() {
        let wav = wav(&[0; 16_000]);
        assert_eq!(wav.len(), 44 + 32_000);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
    }
}
