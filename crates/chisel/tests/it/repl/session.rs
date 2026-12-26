use foundry_compilers::PathStyle;
use foundry_test_utils::TestProject;
use rexpect::process::{PtyProcess, signal::Signal};
use std::{
    fs::File,
    io::{Read, Write},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    thread,
    time::{Duration, Instant},
};

// Some inputs compile and evaluate code before the next prompt is printed; 3s is tight on CI.
const TIMEOUT: Duration = Duration::from_secs(10);
const PROMPT: &str = "➜ ";

/// Testing session for Chisel.
pub struct ChiselSession {
    process: PtyProcess,
    terminal: File,
    /// Chunks of terminal output from the reader thread, which ends when the process exits.
    chunks: Receiver<Vec<u8>>,
    /// Terminal output that has not been consumed yet.
    unread: Vec<u8>,
    project: Box<TestProject>,
    is_repl: bool,
    /// Unread output from the last completed synchronous command.
    output: Option<String>,
}

static SUBCOMMANDS: &[&str] = &["list", "load", "view", "clear-cache", "eval", "help"];

fn is_repl(args: &[String]) -> bool {
    args.is_empty()
        || !SUBCOMMANDS.iter().any(|subcommand| args.iter().any(|arg| arg == subcommand))
}

#[allow(dead_code)]
impl ChiselSession {
    pub fn new(name: &str, flags: &str, init: bool) -> Self {
        let project = foundry_test_utils::TestProject::new(name, PathStyle::Dapptools);
        if init {
            foundry_test_utils::util::initialize(project.root());
            project.initialize_default_contracts();
        }

        let bin = env!("CARGO_BIN_EXE_chisel");
        let mut command = std::process::Command::new(bin);

        // Keep terminal output readable and use a non-interactive editor for `!edit`.
        command.current_dir(project.root());
        command.env("NO_COLOR", "1");
        command.env("TERM", "dumb");
        command.env("EDITOR", "true");

        command.env("ETHERSCAN_API_KEY", foundry_test_utils::rpc::next_etherscan_api_key());

        if !flags.is_empty() {
            command.args(flags.split_whitespace());
        }
        let args = command.get_args().map(|s| s.to_str().unwrap().to_string()).collect::<Vec<_>>();

        let process = PtyProcess::new(command).unwrap();
        let terminal = process.get_file_handle().unwrap();
        let mut reader = terminal.try_clone().unwrap();
        let (sender, chunks) = channel();
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(len @ 1..) = reader.read(&mut buf)
                && sender.send(buf[..len].to_vec()).is_ok()
            {}
        });

        let is_repl = is_repl(&args);
        let mut session = Self {
            process,
            terminal,
            chunks,
            unread: Vec::new(),
            project: Box::new(project),
            is_repl,
            output: None,
        };

        // Expect initial prompt only if we're in the REPL.
        if session.is_repl() {
            session.expect("Welcome to Chisel!");
            session.expect_prompt();
        }

        session
    }

    pub fn project(&self) -> &TestProject {
        &self.project
    }

    pub const fn is_repl(&self) -> bool {
        self.is_repl
    }

    /// Send one complete REPL input and wait for its next prompt.
    ///
    /// Retain the command's output for subsequent `expect` calls. Send multiple independent
    /// inputs separately, or use `sendln_raw` and explicitly consume their prompts.
    #[track_caller]
    pub fn sendln(&mut self, line: &str) {
        self.sendln_raw(line);
        if self.is_repl() {
            self.output = Some(self.read_until_prompt());
        }
    }

    /// Send a line to the REPL without expecting the prompt to appear.
    ///
    /// You might want to call `expect_prompt` after this.
    #[track_caller]
    pub fn sendln_raw(&mut self, line: &str) {
        self.output = None;
        match writeln!(self.terminal, "{line}") {
            Ok(()) => (),
            Err(e) => {
                panic!("failed to send line {line:?}: {e}")
            }
        }
    }

    /// Expect the needle to appear.
    #[track_caller]
    pub fn expect(&mut self, needle: &str) {
        if let Some(output) = &mut self.output {
            let Some(pos) = output.find(needle) else {
                panic!("expected {needle:?} in completed command output: {output:?}");
            };
            output.drain(..pos + needle.len());
            return;
        }
        self.read_until(needle);
    }

    /// Expect the prompt to appear.
    #[track_caller]
    pub fn expect_prompt(&mut self) {
        self.read_until_prompt();
    }

    #[track_caller]
    fn read_until_prompt(&mut self) -> String {
        self.read_until(PROMPT)
    }

    /// Consume the output up to and including `needle`, and return what came before it.
    ///
    /// This is `PtySession::exp_string` without its fixed 100ms sleep between two reads, and it
    /// keeps characters whose bytes arrive in separate reads.
    #[track_caller]
    fn read_until(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(pos) =
                self.unread.windows(needle.len()).position(|w| w == needle.as_bytes())
            {
                let output = String::from_utf8_lossy(&self.unread[..pos]).into_owned();
                self.unread.drain(..pos + needle.len());
                return output;
            }
            match self.chunks.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(chunk) => self.unread.extend(chunk),
                Err(error) => {
                    let reason = match error {
                        RecvTimeoutError::Timeout => "timed out",
                        RecvTimeoutError::Disconnected => "chisel exited",
                    };
                    let output = String::from_utf8_lossy(&self.unread);
                    panic!("{reason} while waiting for {needle:?}: {output:?}");
                }
            }
        }
    }

    /// Expect the prompt to appear `n` times.
    #[track_caller]
    pub fn expect_prompts(&mut self, n: usize) {
        for _ in 0..n {
            self.expect_prompt();
        }
    }
}

impl Drop for ChiselSession {
    fn drop(&mut self) {
        // Dropping a `PtyProcess` that is still alive sleeps for at least 100ms.
        if self.process.signal(Signal::SIGTERM).is_ok() {
            let _ = self.process.wait();
        }
    }
}
