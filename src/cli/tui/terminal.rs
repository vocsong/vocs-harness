//! The terminal itself: its modes, what comes in from it, and giving it to another program for a
//! while.

use std::{
    io::{self, Write},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context as _, bail};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind},
    terminal,
};
use tokio::sync::mpsc;

use super::keys::typed;
use crate::{proc, util::lock};

/// Asks for pasted text in one piece, for news about the focus, and for keys that older terminals
/// cannot tell apart. The Windows console reports all of that in its own way.
const ENTER: &str = if cfg!(windows) { "" } else { "\x1b[?2004h\x1b[?1004h\x1b[>1u" };
const LEAVE: &str = if cfg!(windows) {
    "\x1b[?2026l\x1b[0m\x1b[?25h"
} else {
    "\x1b[?2026l\x1b[0m\x1b[<u\x1b[?1004l\x1b[?2004l\x1b[?25h"
};

/// How often the thread that waits for input looks up.
const LOOK_UP: Duration = Duration::from_millis(100);

#[derive(Debug, PartialEq)]
pub enum Input {
    Key(KeyEvent),
    Paste(String),
    /// The terminal has another size.
    Resize,
    Focus(bool),
    /// The terminal is gone.
    Closed,
}

/// Columns and rows.
pub fn size() -> (usize, usize) {
    let (columns, rows) = terminal::size().unwrap_or((80, 24));
    (usize::from(columns.max(1)), usize::from(rows.max(1)))
}

/// Whether the user wants colors, by the convention of no-color.org.
pub fn has_colors() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

fn send(sequence: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(sequence.as_bytes()).and_then(|()| out.flush());
}

fn restore() {
    send(LEAVE);
    let _ = terminal::disable_raw_mode();
}

/// Has the terminal in the mode that the interface needs, until it is dropped.
pub struct Terminal {
    gate: Arc<Gate>,
}

impl Terminal {
    /// Problems in the background are written to `log`, because they would end up in the middle of
    /// the screen.
    pub fn enter(log: PathBuf) -> anyhow::Result<(Self, mpsc::UnboundedReceiver<Input>)> {
        #[cfg(windows)]
        if !crossterm::ansi_support::supports_ansi() {
            bail!("this console is too old for the interface; use -p, or Windows Terminal");
        }
        if std::env::var("TERM").is_ok_and(|term| term == "dumb") {
            bail!("this terminal cannot move its cursor (TERM=dumb); use -p");
        }
        terminal::enable_raw_mode().context("cannot use the terminal")?;
        send(ENTER);

        let own = std::thread::current().id();
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == own {
                restore();
                eprintln!();
                usual(info);
            } else {
                let _ = std::fs::create_dir_all(log.parent().unwrap_or(&log));
                let file = std::fs::OpenOptions::new().create(true).append(true).open(&log);
                let _ = file.and_then(|mut file| writeln!(file, "{info}"));
            }
        }));

        let gate = Arc::new(Gate::default());
        let (sender, inputs) = mpsc::unbounded_channel();
        std::thread::Builder::new().name("input".into()).spawn({
            let gate = gate.clone();
            move || read(&gate, &sender)
        })?;
        Ok((Self { gate }, inputs))
    }

    /// Gives the terminal back for a while. The keys go to whoever uses it then.
    pub fn pause(&self) -> Pause<'_> {
        self.gate.close();
        restore();
        Pause { terminal: self }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.gate.set(State::Ended);
        restore();
    }
}

/// The terminal belongs to someone else until this is dropped.
pub struct Pause<'a> {
    terminal: &'a Terminal,
}

impl Drop for Pause<'_> {
    fn drop(&mut self) {
        let _ = terminal::enable_raw_mode();
        send(ENTER);
        self.terminal.gate.set(State::Reading);
    }
}

// Input ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq)]
enum State {
    #[default]
    Reading,
    /// The thread is to stop reading.
    Closing,
    /// It has stopped.
    Closed,
    Ended,
}

/// Lets the thread that reads wait.
#[derive(Default)]
struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

impl Gate {
    fn set(&self, state: State) {
        *lock(&self.state) = state;
        self.changed.notify_all();
    }

    /// Returns once nobody reads any more.
    fn close(&self) {
        self.set(State::Closing);
        let wait = self
            .changed
            .wait_timeout_while(lock(&self.state), 5 * LOOK_UP, |state| *state == State::Closing);
        drop(wait);
    }

    /// Returns when it is time to read, or false if it is over.
    fn pass(&self) -> bool {
        let mut state = lock(&self.state);
        loop {
            match *state {
                State::Reading => return true,
                State::Ended => return false,
                State::Closing => {
                    *state = State::Closed;
                    self.changed.notify_all();
                }
                State::Closed => {}
            }
            state = self.changed.wait(state).unwrap_or_else(|poison| poison.into_inner());
        }
    }
}

fn read(gate: &Gate, inputs: &mpsc::UnboundedSender<Input>) {
    let mut burst = Burst::default();
    let mut known = size();
    while gate.pass() {
        let mut found = Vec::new();
        match event::poll(burst.patience().unwrap_or(LOOK_UP)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Release => {}
                // Everywhere else the terminal says what was pasted.
                Ok(Event::Key(key)) if cfg!(windows) => found = burst.add(key, Instant::now()),
                Ok(Event::Key(key)) => found.push(Input::Key(key)),
                Ok(Event::Paste(text)) => found.push(Input::Paste(text)),
                Ok(Event::FocusGained) => found.push(Input::Focus(true)),
                Ok(Event::FocusLost) => found.push(Input::Focus(false)),
                Ok(_) => {}
                Err(_) => found.push(Input::Closed),
            },
            Ok(false) => found = burst.end(Instant::now()),
            Err(_) => found.push(Input::Closed),
        }
        // Not every console reports a new size.
        let now = size();
        if now != known {
            known = now;
            found.push(Input::Resize);
        }
        for input in found {
            let is_over = input == Input::Closed;
            if inputs.send(input).is_err() || is_over {
                return;
            }
        }
    }
}

/// Tells pasted text from typed text by how fast it comes.
#[derive(Default)]
struct Burst {
    keys: Vec<KeyEvent>,
    /// When the last pasted text ended.
    pasted: Option<Instant>,
}

/// So many characters at once were not typed.
const PASTED: usize = 4;

impl Burst {
    /// How long to wait for the next key, if there are some already.
    fn patience(&self) -> Option<Duration> {
        let millis = match self.keys.len() {
            0 => return None,
            // The last line of a pasted text can come late, and its end must not send the text.
            1 if self.pasted.is_some() => 120,
            count if count < PASTED => 8,
            _ => 60,
        };
        Some(Duration::from_millis(millis))
    }

    fn add(&mut self, key: KeyEvent, now: Instant) -> Vec<Input> {
        let is_long_ago = |pasted: Instant| now.duration_since(pasted) > Duration::from_millis(120);
        if self.keys.is_empty() && self.pasted.is_some_and(is_long_ago) {
            self.pasted = None;
        }
        let plain = key.modifiers.is_empty();
        let breaks = matches!(key.code, KeyCode::Enter | KeyCode::Tab) && plain;
        if breaks || typed(&key).is_some() {
            if self.keys.is_empty() && !breaks {
                self.pasted = None;
            }
            self.keys.push(key);
            return Vec::new();
        }
        let mut found = self.end(now);
        found.push(Input::Key(key));
        found
    }

    /// No more keys came for a while.
    fn end(&mut self, now: Instant) -> Vec<Input> {
        let keys = std::mem::take(&mut self.keys);
        let is_enter = |key: &KeyEvent| key.code == KeyCode::Enter;
        if let [key] = &keys[..]
            && is_enter(key)
            && self.pasted.take().is_some()
        {
            // The end of the last pasted line.
            return Vec::new();
        }
        if keys.len() < PASTED && !(keys.len() > 1 && keys.iter().any(is_enter)) {
            return keys.into_iter().map(Input::Key).collect();
        }
        self.pasted = Some(now);
        let text = keys.iter().filter_map(|key| match key.code {
            KeyCode::Enter => Some('\n'),
            KeyCode::Tab => Some('\t'),
            KeyCode::Char(c) => Some(c),
            _ => None,
        });
        vec![Input::Paste(text.collect())]
    }
}

// Other programs ---------------------------------------------------------------------------------

/// The user's editor, as they would write it on the command line.
fn editor() -> String {
    let set = ["VISUAL", "EDITOR"].iter().filter_map(|name| std::env::var(name).ok());
    set.into_iter().find(|value| !value.trim().is_empty()).unwrap_or_else(|| {
        let usual: &[&str] = if cfg!(windows) { &["notepad"] } else { &["nano", "vim", "vi"] };
        let found = usual.iter().find(|name| proc::which(name).is_some());
        (*found.unwrap_or(&usual[0])).to_owned()
    })
}

/// Splits a command at its spaces. Quotes keep a path together.
fn words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = None::<String>;
    let mut quote = None;
    for c in command.chars() {
        match quote {
            Some(end) if c == end => quote = None,
            Some(_) => word.get_or_insert_default().push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            None if c.is_whitespace() => words.extend(word.take()),
            None => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

/// Lets the user change a text in their own editor. The terminal has to be free for it.
pub async fn edit(text: &str) -> anyhow::Result<String> {
    let dir = std::env::temp_dir().join(format!("vh-{}", crate::util::random_id(8)));
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("prompt.md");
    let result = async {
        std::fs::write(&file, text)?;
        let editor = editor();
        let words = words(&editor);
        let (name, arguments) = words.split_first().context("no editor is set")?;
        let status = proc::program(name).args(arguments).arg(&file).status().await;
        let status = status.with_context(|| format!("cannot start {name}"))?;
        if !status.success() {
            bail!("{name} ended with {status}, so nothing was changed");
        }
        Ok(std::fs::read_to_string(&file)?)
    };
    let result = result.await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Stops the whole program until the shell brings it back.
#[cfg(unix)]
pub fn suspend() {
    // SAFETY: raising a signal has no preconditions.
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
}

/// Resolves when the system wants the program to end, for example because the window was closed.
pub async fn asked_to_end() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut hangup)) =
            (signal(SignalKind::terminate()), signal(SignalKind::hangup()))
        else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = hangup.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_close, ctrl_shutdown};
        let (Ok(mut close), Ok(mut shutdown)) = (ctrl_close(), ctrl_shutdown()) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = close.recv() => {}
            _ = shutdown.recv() => {}
        }
    }
}

/// While another program has the terminal, Ctrl+C is meant for that one.
pub async fn ignore_interrupts() {
    while tokio::signal::ctrl_c().await.is_ok() {}
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyModifiers;

    use super::*;

    /// Feeds a text to a burst. A bar is a pause, and `\u{1}` is Ctrl+A.
    fn heard(text: &str, pause: Duration) -> Vec<String> {
        let mut burst = Burst::default();
        let mut now = Instant::now();
        let mut found = Vec::new();
        for c in text.chars() {
            now += Duration::from_millis(1);
            let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
            match c {
                '|' => {
                    if let Some(patience) = burst.patience().filter(|patience| *patience <= pause) {
                        found.extend(burst.end(now + patience));
                    }
                    now += pause;
                }
                '\n' => found.extend(burst.add(key(KeyCode::Enter), now)),
                '\u{1}' => {
                    let key = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
                    found.extend(burst.add(key, now));
                }
                c => found.extend(burst.add(key(KeyCode::Char(c)), now)),
            }
        }
        found.extend(burst.end(now));
        let show = |input: Input| match input {
            Input::Paste(text) => format!("paste {text:?}"),
            Input::Key(key) => format!("{}", key.code),
            other => format!("{other:?}"),
        };
        found.into_iter().map(show).collect()
    }

    #[test]
    fn typed_keys_are_not_pasted_text() {
        let typing = Duration::from_millis(30);
        assert_eq!(heard("h|i|\n", typing), ["h", "i", "Enter"]);
        // Two keys can be pressed at almost the same time.
        assert_eq!(heard("hi|\u{1}", typing), ["h", "i", "a"]);
    }

    #[test]
    fn pasted_text_is_one_input() {
        let pause = Duration::from_millis(100);
        assert_eq!(heard("hello world", pause), ["paste \"hello world\""]);
        assert_eq!(heard("a\nb\n|", pause), ["paste \"a\\nb\\n\""]);
        // Its last line end comes late, and does not send it.
        assert_eq!(heard("one\ntwo|\n", pause), ["paste \"one\\ntwo\""]);
        assert_eq!(heard("one\ntwo|\nthree", pause), ["paste \"one\\ntwo\"", "paste \"\\nthree\""]);
        // The user presses enter a moment later.
        let later = Duration::from_millis(300);
        assert_eq!(heard("one\ntwo|\n", later), ["paste \"one\\ntwo\"", "Enter"]);
        assert_eq!(heard("abcd\u{1}", pause), ["paste \"abcd\"", "a"]);
    }

    #[test]
    fn a_gate_waits_until_the_reader_has_stopped() {
        let gate = Arc::new(Gate::default());
        let reader = std::thread::spawn({
            let gate = gate.clone();
            move || {
                let mut passes = 0;
                while gate.pass() {
                    passes += 1;
                    std::thread::sleep(Duration::from_millis(1));
                }
                passes
            }
        });
        gate.close();
        assert!(*lock(&gate.state) == State::Closed);
        gate.set(State::Reading);
        std::thread::sleep(Duration::from_millis(20));
        gate.set(State::Ended);
        assert!(reader.join().unwrap() > 0);
    }

    #[test]
    fn commands_are_split_like_in_a_shell() {
        assert_eq!(words("code --wait"), ["code", "--wait"]);
        assert_eq!(
            words(r#""C:\Program Files\x\e.exe" -n ''"#),
            [r"C:\Program Files\x\e.exe", "-n", ""]
        );
        assert_eq!(words("  "), Vec::<String>::new());
    }
}
