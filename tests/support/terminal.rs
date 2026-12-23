//! The real program in a pseudo-terminal, as a person sees and uses it.

use std::{
    io::{Read, Write},
    num::NonZero,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use super::{
    PATIENCE,
    program::{World, credentials},
};

/// Keys that come closer together than this could be taken for pasted text.
const PAUSE: Duration = Duration::from_millis(200);

type Writer = Arc<Mutex<Box<dyn Write + Send>>>;

pub struct Terminal {
    child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    keys: Writer,
    parser: Arc<Mutex<vt100::Parser>>,
}

fn size(columns: u16, rows: u16) -> PtySize {
    PtySize { rows, cols: columns, pixel_width: 0, pixel_height: 0 }
}

fn number(value: u16) -> NonZero<u16> {
    NonZero::new(value).expect("not zero")
}

/// Keeps what a terminal of this size would show.
pub fn parser(columns: u16, rows: u16) -> vt100::Parser {
    vt100::Parser::new(number(rows), number(columns), 5000)
}

impl Terminal {
    /// Starts `vh` in a terminal with 90 columns and 40 rows.
    pub fn start(world: &World, args: &[&str]) -> Self {
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_vh"));
        command.args(args);
        command.cwd(world.work.path());
        command.env("HOME", world.user.path());
        command.env("USERPROFILE", world.user.path());
        command.env("VH_HOME", world.home().0);
        command.env("TERM", "xterm-256color");
        for name in credentials().chain(["NO_COLOR".to_owned()]) {
            command.env_remove(name);
        }
        let pair = native_pty_system().openpty(size(90, 40)).unwrap();
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);

        let mut output = pair.master.try_clone_reader().unwrap();
        let keys: Writer = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        let parser = Arc::new(Mutex::new(parser(90, 40)));
        std::thread::spawn({
            let (keys, parser) = (keys.clone(), parser.clone());
            move || {
                let mut bytes = [0; 8192];
                while let Ok(count @ 1..) = output.read(&mut bytes) {
                    // Windows asks where the cursor is, and waits for the answer.
                    if bytes[..count].windows(4).any(|part| part == b"\x1b[6n") {
                        let _ = keys.lock().unwrap().write_all(b"\x1b[1;1R");
                    }
                    parser.lock().unwrap().process(&bytes[..count]);
                }
            }
        });
        Self { child, master: pair.master, keys, parser }
    }

    fn parser(&self) -> MutexGuard<'_, vt100::Parser> {
        self.parser.lock().unwrap()
    }

    /// What can be seen now.
    pub fn screen(&self) -> String {
        visible(self.parser().screen())
    }

    /// The same, with everything that has scrolled away.
    pub fn everything(&self) -> String {
        let mut parser = self.parser();
        let screen = parser.screen_mut();
        let rows = usize::from(screen.size().0.get());
        screen.set_scrollback(usize::MAX);
        let mut hidden = screen.scrollback();
        let mut text = String::new();
        while hidden > 0 {
            let shown = visible(screen);
            shown.split('\n').take(hidden.min(rows)).for_each(|line| {
                text.push_str(line);
                text.push('\n');
            });
            hidden = hidden.saturating_sub(rows);
            screen.set_scrollback(hidden);
        }
        text + &visible(screen)
    }

    /// What is in the row of the cursor, in front of it.
    fn before_cursor(&self) -> String {
        let parser = self.parser();
        let screen = parser.screen();
        let (row, column) = screen.cursor_position();
        screen.contents_between(row, 0, row, column)
    }

    /// Whether the cursor is visible.
    pub fn has_cursor(&self) -> bool {
        !self.parser().screen().hide_cursor()
    }

    /// Waits until the screen is as it should be.
    #[track_caller]
    pub fn wait_until<'a>(
        &'a self,
        what: &'a str,
        is_so: impl Fn(&str) -> bool + 'a,
    ) -> impl Future<Output = ()> + 'a {
        let place = std::panic::Location::caller();
        async move {
            let began = Instant::now();
            while !is_so(&self.screen()) {
                if began.elapsed() > PATIENCE {
                    panic!("{place}: this did not come: {what}\n{}", self.screen());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    #[track_caller]
    pub fn wait_for<'a>(&'a self, text: &'a str) -> impl Future<Output = ()> + 'a {
        self.wait_until(text, move |screen| screen.contains(text))
    }

    fn write(&self, bytes: &[u8]) {
        let mut keys = self.keys.lock().unwrap();
        keys.write_all(bytes).and_then(|()| keys.flush()).unwrap();
    }

    /// Presses enter again and again until there is a certain text.
    pub async fn hammer_enter_until(&self, text: &str) {
        let began = Instant::now();
        while !self.screen().contains(text) {
            assert!(began.elapsed() < PATIENCE, "this did not come: {text}\n{}", self.screen());
            self.write(b"\r");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Presses keys, one after the other.
    pub async fn press(&self, keys: &str) {
        for key in keys.split(' ') {
            let bytes: &[u8] = match key {
                "enter" => b"\r",
                "alt+enter" => b"\x1b\r",
                "escape" => b"\x1b",
                "tab" => b"\t",
                "space" => b" ",
                "shift+tab" => b"\x1b[Z",
                "up" => b"\x1b[A",
                "down" => b"\x1b[B",
                "right" => b"\x1b[C",
                "ctrl+c" => b"\x03",
                "ctrl+d" => b"\x04",
                "ctrl+o" => b"\x0f",
                "ctrl+r" => b"\x12",
                other => other.as_bytes(),
            };
            self.write(bytes);
            tokio::time::sleep(PAUSE).await;
        }
    }

    /// Goes from choice to choice, and takes the last one. Each key waits until the one before has
    /// arrived, because a busy computer can deliver them together, as if they were pasted.
    pub async fn choose(&self, steps: &[(&str, &str)]) {
        for (key, choice) in steps {
            self.press(key).await;
            self.wait_for(&format!("› {choice}")).await;
        }
        self.press("enter").await;
    }

    /// Writes a text of one line.
    pub async fn write_text(&self, text: &str) {
        self.write(text.as_bytes());
        // The same text can be somewhere else on the screen.
        self.wait_until(text, |_| self.before_cursor().ends_with(text)).await;
        tokio::time::sleep(PAUSE).await;
    }

    /// Writes a line and sends it.
    pub async fn send(&self, text: &str) {
        self.write_text(text).await;
        self.press("enter").await;
    }

    /// Pastes a text.
    pub async fn paste(&self, text: &str) {
        let text = text.replace('\n', "\r");
        let text = if cfg!(windows) { text } else { format!("\x1b[200~{text}\x1b[201~") };
        self.write(text.as_bytes());
        tokio::time::sleep(PAUSE).await;
    }

    pub fn resize(&self, columns: u16, rows: u16) {
        self.master.resize(size(columns, rows)).unwrap();
        self.parser().screen_mut().set_size(number(rows), number(columns));
    }

    /// Waits until the program has ended.
    pub async fn exit_code(&mut self) -> u32 {
        let began = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                // The last output can still be on its way.
                tokio::time::sleep(PAUSE).await;
                return status.exit_code();
            }
            assert!(began.elapsed() < PATIENCE, "it still runs:\n{}", self.screen());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn visible(screen: &vt100::Screen) -> String {
    let lines: Vec<String> =
        screen.rows(0, u16::MAX).map(|line| line.trim_end().to_owned()).collect();
    lines.join("\n").trim_end().to_owned()
}
