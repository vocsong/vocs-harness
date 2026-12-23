//! The interface of the real `vh` program in a pseudo-terminal, against the mock API.

mod support;

use std::time::{Duration, Instant};

use serde_json::json;
use support::{PATIENCE, Reply, call, program::World, terminal::Terminal, text};

/// The interface is ready for a prompt.
const READY: &str = "What should be done?";

async fn start(world: &World, args: &[&str]) -> Terminal {
    let terminal = Terminal::start(world, args);
    terminal.wait_for(READY).await;
    // Before the agent is ready, this says something else.
    terminal.wait_for("Claude Opus").await;
    terminal
}

#[tokio::test]
async fn a_prompt_is_answered_and_the_session_goes_on_later() {
    let world = World::new([
        Reply::text("It has **two** parts:\n\n- one\n- two"),
        Reply::text("The third one is new."),
    ])
    .await;
    let mut vh = start(&world, &[]).await;
    vh.send("how many parts are there?").await;
    vh.wait_for("- two").await;
    let screen = vh.screen();
    assert!(screen.contains("> how many parts are there?"), "{screen}");
    assert!(screen.contains("It has two parts:"), "Markdown is shown as text:\n{screen}");
    vh.wait_until("the end of the reply", |screen| !screen.contains("to stop")).await;
    vh.send("/export page.html").await;
    vh.wait_for("Written to ").await;
    let page = std::fs::read_to_string(world.path("page.html")).unwrap();
    assert!(page.contains("<strong>two</strong> parts"), "{page}");
    vh.press("ctrl+d").await;
    assert_eq!(vh.exit_code().await, 0);
    let screen = vh.screen();
    assert!(screen.contains("Go on with this session: vh -r "), "{screen}");
    assert!(!screen.contains("ask before changes"), "the live area is gone:\n{screen}");
    assert!(vh.has_cursor());

    let mut vh = Terminal::start(&world, &["-c", "and now?"]);
    vh.wait_for("The third one is new.").await;
    let screen = vh.screen();
    let place = |text: &str| screen.find(text).unwrap_or_else(|| panic!("no {text}:\n{screen}"));
    assert!(place("> how many parts") < place("- two"));
    assert!(place("- two") < place("> and now?"));
    vh.wait_until("the end of the reply", |screen| !screen.contains("to stop")).await;
    vh.press("ctrl+c ctrl+c").await;
    assert_eq!(vh.exit_code().await, 0);
    assert_eq!(world.api.calls().len(), 2);
    world.check_history();
}

#[tokio::test]
async fn a_command_waits_for_the_answer() {
    let make = |name: &str| Reply::call("bash", json!({"command": format!("mkdir {name}")}));
    let world = World::new([
        make("first"),
        make("second"),
        Reply::text("Then I'll stop here."),
        make("third"),
        Reply::text("All of them are there."),
    ])
    .await;
    let vh = start(&world, &[]).await;
    vh.send("make some folders").await;
    vh.wait_for("mkdir first").await;
    vh.wait_for("Run this command?").await;
    assert!(!world.path("first").exists());
    tokio::time::sleep(Duration::from_millis(400)).await;
    vh.press("down").await;
    vh.wait_for("› 2. Yes, and allow commands like").await;
    vh.press("y").await;
    vh.wait_for("› 1. Yes").await;
    assert!(vh.screen().contains("Run this command?"), "a letter is no answer:\n{}", vh.screen());
    vh.press("enter").await;

    vh.wait_for("mkdir second").await;
    vh.wait_for("Run this command?").await;
    assert!(world.path("first").exists());
    tokio::time::sleep(Duration::from_millis(400)).await;
    // This begins with the number of a choice that would allow it.
    vh.press("2 space a r e").await;
    vh.send(" too many").await;
    vh.wait_for("Then I'll stop here.").await;
    assert!(!world.path("second").exists());
    let answer = world.api.calls()[2].last_input();
    assert!(answer.contains("2 are too many"), "{answer}");

    // The second choice allows such commands from now on.
    vh.send("again").await;
    vh.wait_for("mkdir third").await;
    vh.wait_for("Run this command?").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    vh.choose(&[("2", "2. Yes, and allow commands like")]).await;
    vh.wait_for("All of them are there.").await;
    assert!(world.path("third").exists());
    vh.send("/permissions").await;
    vh.wait_for("- Bash(mkdir:*)").await;
    world.check_history();
}

#[tokio::test]
async fn whoever_is_typing_does_not_answer_by_accident() {
    // On a computer that is so busy that keys come a second late, nobody seems to be typing.
    let began = Instant::now();
    while !a_question_waits_for_a_pause().await {
        assert!(began.elapsed() < PATIENCE, "the question takes the keys while someone is typing");
    }
}

/// Returns whether the keys came so fast that the question had to wait.
async fn a_question_waits_for_a_pause() -> bool {
    let call = Reply::call("bash", json!({"command": "mkdir made"}));
    let world = World::new([call.slowly(Duration::from_millis(100)), Reply::text("Done.")]).await;
    let vh = start(&world, &[]).await;
    vh.send("make a folder").await;
    let mut field = "> ".to_owned();
    let asks = |screen: &str| screen.contains("Run this command?");
    while !asks(&vh.screen()) || field.len() < 14 {
        field.push('y');
        vh.press("y").await;
        vh.wait_until("the key", |screen| screen.contains(&field) || !screen.contains("\n> y"))
            .await;
        assert!(!world.path("made").exists());
        if !vh.screen().contains(&field) {
            return false;
        }
        assert!(field.len() < 100, "{}", vh.screen());
    }

    // Whoever goes on typing just when the question has come means the field.
    vh.wait_until("the question alone", |screen| !screen.contains(&field)).await;
    vh.press("z").await;
    let more = format!("{field}z");
    vh.wait_until("the key", |screen| screen.contains(&more) || screen.contains("\n     z")).await;
    if !vh.screen().contains(&more) {
        return false;
    }
    field = more;

    // After a pause the question gets the keys, and the text waits.
    vh.wait_until("the question alone", |screen| !screen.contains(&field)).await;
    vh.press("enter").await;
    assert!(asks(&vh.screen()), "this was meant for the text:\n{}", vh.screen());
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!world.path("made").exists());
    vh.press("enter").await;
    vh.wait_for("Done.").await;
    vh.wait_for(&field).await;
    assert!(world.path("made").exists());
    true
}

/// Or Enter would find the cursor at "Yes".
#[tokio::test]
async fn going_to_a_choice_counts_from_the_first_moment() {
    let run = |command: &str| call("bash", json!({"command": command}));
    let wait = "until [ -e go ]; do sleep 0.1; done";
    let world = World::new([
        Reply::new([run(wait)]),
        Reply::new([run("mkdir first"), run("mkdir second")]),
        Reply::text("I see."),
    ])
    .await;
    let vh = start(&world, &["--allow", &format!("Bash({wait})")]).await;
    vh.send("make two folders").await;
    vh.wait_for("until [ -e go ]").await;
    vh.write_text("also rename").await;
    vh.wait_for("> also rename").await;
    std::fs::write(world.path("go"), "").unwrap();
    let is_alone = |screen: &str| !screen.contains("> also rename");
    for name in ["mkdir first", "mkdir second"] {
        vh.wait_for(name).await;
        vh.wait_until("the question alone", is_alone).await;
        vh.press("up").await;
        vh.wait_for("› 4. No, and tell the agent").await;
        vh.write_text("not now").await;
        vh.wait_for("     not now").await;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        vh.press("enter").await;
    }
    vh.wait_for("I see.").await;
    vh.wait_for("> also rename").await;
    assert!(!world.path("first").exists() && !world.path("second").exists());
    let results = world.api.calls()[2].last_input();
    assert_eq!(results.matches("said: not now").count(), 2, "{results}");
    assert_eq!(world.api.calls().len(), 3, "nothing else was sent");
}

#[tokio::test]
async fn a_reply_is_shown_while_it_arrives_and_can_be_stopped() {
    // More than fits on the screen. This reply never ends, so what is shown was shown before its end.
    let lines: Vec<String> = (1..=60).map(|number| format!("line {number}")).collect();
    let world =
        World::new([Reply::Hang(vec![text(&lines.join("  \n"))]), Reply::text("Yes?")]).await;
    let vh = start(&world, &[]).await;
    vh.send("count").await;
    vh.wait_for("line 60").await;
    let screen = vh.screen();
    assert!(screen.contains("esc to stop"), "{screen}");
    // This waits, and comes back when the agent is stopped.
    vh.send("something else").await;
    vh.wait_for("next: something else").await;
    vh.press("escape").await;
    vh.wait_for("Stopped.").await;
    vh.wait_for("> something else").await;
    assert_eq!(world.api.calls().len(), 1);
    vh.press("enter").await;
    vh.wait_for("Yes?").await;
    let everything = vh.everything();
    for number in 1..=60 {
        let line = format!("\nline {number}\n");
        assert_eq!(everything.matches(&line).count(), 1, "{line}\n{everything}");
    }
    world.check_history();
}

#[tokio::test]
async fn going_back_restores_the_prompt_and_the_files() {
    let write = |text: &str| Reply::call("write", json!({"path": "a.txt", "content": text}));
    let world = World::new([
        write("one\n"),
        Reply::text("Written."),
        write("two\n"),
        Reply::text("Changed."),
    ])
    .await;
    let vh = start(&world, &["--permission-mode", "acceptEdits"]).await;
    vh.send("write one").await;
    vh.wait_for("Written.").await;
    vh.send("now write two").await;
    vh.wait_for("Changed.").await;
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    let content = || std::fs::read_to_string(world.path("a.txt")).unwrap();
    assert_eq!(content(), "two\n");

    vh.send("/rewind").await;
    vh.wait_for("Go back to just before which prompt?").await;
    vh.wait_for("now write two  1 file changed since").await;
    vh.press("enter").await;
    vh.wait_for("- a.txt").await;
    vh.choose(&[("down", "2. "), ("1", "1. ")]).await;
    vh.wait_for("Files are as they were then: a.txt").await;
    assert_eq!(content(), "one\n");
    let screen = vh.screen();
    assert!(!screen.contains("Changed."), "{screen}");
    assert!(screen.contains("\n> now write two\n"), "it is in the field:\n{screen}");
}

#[tokio::test]
async fn questions_and_plans_are_answered_in_the_terminal() {
    let options = json!([{"label": "Red", "description": "Warm"}, {"label": "Blue"}]);
    let world = World::new([
        Reply::call("ask_user", json!({"question": "Which color?", "options": options})),
        Reply::call("exit_plan", json!({"plan": "# The plan\n\n1. Paint it blue"})),
        Reply::text("It is blue now."),
    ])
    .await;
    let vh = start(&world, &["--permission-mode", "plan"]).await;
    vh.send("paint the house").await;
    vh.wait_for("1. Red").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    vh.choose(&[("down", "2. Blue")]).await;
    vh.wait_for("Carry out this plan?").await;
    let screen = vh.screen();
    assert!(screen.contains("1. Paint it blue"), "{screen}");
    assert_eq!(world.api.calls()[1].last_input(), "The user answered: Blue");
    tokio::time::sleep(Duration::from_millis(400)).await;
    vh.choose(&[("down", "2. Yes, and ask"), ("y", "1. Yes")]).await;
    vh.wait_for("It is blue now.").await;
    vh.wait_for("accept edits (shift+tab)").await;
    world.check_history();
}

/// A project with a hook that writes `ran.txt`.
async fn with_a_hook<const N: usize>(replies: [Reply; N]) -> World {
    let world = World::new(replies).await;
    let settings = json!({
        "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo x > ran.txt"}]}]},
    });
    std::fs::create_dir(world.path(".vocs-harness")).unwrap();
    std::fs::write(world.path(".vocs-harness/settings.json"), settings.to_string()).unwrap();
    world
}

#[tokio::test]
async fn keys_from_before_a_question_do_not_answer_it() {
    // A computer that is very busy can deliver them later than anybody could have pressed them.
    for _ in 0..3 {
        let world = with_a_hook([]).await;
        let vh = Terminal::start(&world, &[]);
        vh.hammer_enter_until("Do you trust").await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        if vh.screen().contains("Do you trust") {
            return;
        }
    }
    panic!("the project is trusted, although nobody has read the question");
}

#[tokio::test]
async fn a_project_has_to_be_trusted_first() {
    let world = with_a_hook([Reply::text("Hello."), Reply::text("Hello again.")]).await;
    let mut vh = Terminal::start(&world, &["hi"]);
    vh.wait_for("- runs a command at Stop: echo x > ran.txt").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    vh.choose(&[("n", "3. No, leave them off")]).await;
    vh.wait_for("Hello.").await;
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    vh.press("ctrl+d").await;
    vh.exit_code().await;
    assert!(!world.path("ran.txt").exists());

    // The answer is remembered, and can be changed.
    let mut vh = start(&world, &[]).await;
    vh.wait_for("/trust shows them.").await;
    vh.send("/trust").await;
    vh.wait_for("Yes, from the next start on").await;
    vh.choose(&[("down", "2. No"), ("y", "1. Yes")]).await;
    vh.press("ctrl+d").await;
    vh.exit_code().await;
    let vh = Terminal::start(&world, &["hi"]);
    vh.wait_for("Hello again.").await;
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    assert!(world.path("ran.txt").exists());
}

#[tokio::test]
async fn trust_from_the_command_line_is_a_decision_as_well() {
    let world = World::new([]).await;
    let dir = world.path(".vocs-harness");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("settings.json"), r#"{"permissions": {"allow": ["Bash"]}}"#).unwrap();
    for (keys, code, end) in [("enter", 1, "Not trusted: "), ("y enter", 0, "\nTrusted: ")] {
        let mut vh = Terminal::start(&world, &["trust"]);
        vh.wait_for("[y/N]").await;
        assert!(vh.screen().contains("- allows"), "{}", vh.screen());
        vh.press(keys).await;
        assert_eq!(vh.exit_code().await, code);
        assert!(vh.screen().contains(end), "{}", vh.screen());
    }
}

#[tokio::test]
async fn the_model_is_the_one_that_was_written() {
    let world = World::new([]).await;
    let vh = start(&world, &[]).await;
    vh.send("/fork").await;
    vh.wait_for("There is no saved conversation to copy.").await;
    // Newer ones begin like this, too, and are offered.
    vh.send("/model claude-opus-5").await;
    vh.wait_for("The model is Claude Opus 5.\n").await;
    vh.send("/model openai/gpt-5.5").await;
    vh.wait_for("There are no credentials for openai. Set OPENAI_API_KEY.").await;
    let screen = vh.screen();
    assert!(screen.contains("(shift+tab) · Claude Opus 5 medium"), "it stays:\n{screen}");
}

#[tokio::test]
async fn pasted_text_and_shell_commands_are_not_sent_by_accident() {
    let world = World::new([Reply::text("I see.")]).await;
    let vh = start(&world, &[]).await;
    vh.paste("first\nsecond\n").await;
    vh.wait_for("  second").await;
    let long: String = (1..=30).map(|number| format!("row {number}\n")).collect();
    vh.paste(&long).await;
    vh.wait_for("[Pasted text #1, 30 lines]").await;
    assert_eq!(world.api.calls().len(), 0);
    vh.press("ctrl+c").await;

    vh.send("!echo from-the-shell").await;
    vh.wait_until("its end", |screen| {
        screen.contains("\n  from-the-shell\n") && !screen.contains("to stop")
    })
    .await;
    assert_eq!(world.api.calls().len(), 0);
    vh.send("/no-such-command").await;
    vh.wait_for("There is no command /no-such-command").await;
    vh.press("ctrl+c").await;
    vh.send("what do you see?").await;
    vh.wait_for("I see.").await;
    let calls = world.api.calls();
    assert!(calls[0].transcript().contains("from-the-shell"), "{}", calls[0].transcript());
    world.check_history();
}

#[tokio::test]
async fn a_new_size_keeps_the_conversation() {
    let long =
        "All these words belong into one line, if there is enough room for all of them here.";
    let world = World::new([Reply::text(long)]).await;
    let vh = start(&world, &[]).await;
    vh.send("say something long").await;
    vh.wait_for(long).await;
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    // The terminal itself wraps what is there. Then the program draws it anew, one column narrower.
    vh.resize(50, 30);
    let widest = |text: &str| text.lines().map(|line| line.chars().count()).max();
    vh.wait_until("a narrower conversation", |screen| widest(screen) == Some(49)).await;
    let everything = vh.everything();
    assert!(everything.contains("line, if there is\nenough room for all"), "{everything}");
    assert_eq!(everything.matches("> say something long").count(), 1, "{everything}");
    vh.resize(120, 30);
    vh.wait_for(long).await;
}

#[tokio::test]
async fn a_refused_prompt_comes_back_to_be_changed() {
    let world = World::new([
        Reply::refusal(Vec::new()),
        Reply::new([text("That's fine."), call("read", json!({"path": "none.txt"}))]),
        Reply::text("Done."),
    ])
    .await;
    let vh = start(&world, &[]).await;
    vh.send("do something bad").await;
    vh.wait_for("The model declined to answer").await;
    vh.wait_until("the prompt in the field", |screen| screen.contains("\n> do something bad\n"))
        .await;
    vh.press("ctrl+c").await;
    vh.send("do something good").await;
    vh.wait_for("Done.").await;
    let calls = world.api.calls();
    assert!(!calls[1].transcript().contains("something bad"), "{}", calls[1].transcript());
    world.check_history();
}

/// Sent again, it would not be the same without its file.
#[tokio::test]
async fn a_command_that_is_not_sent_comes_back_as_it_was_written() {
    let world = World::new([
        Reply::new([call("bash", json!({"command": "sleep 60"}))]),
        Reply::text("I see it."),
    ])
    .await;
    let dir = world.path(".vocs-harness/commands");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("make.md"), "Made: !`mkdir made; echo it`").unwrap();
    std::fs::write(dir.join("note.md"), "Take a note: $1").unwrap();
    let vh = start(&world, &[]).await;
    let field = |text: &'static str| {
        let line = format!("\n> {text}\n");
        vh.wait_until("the text in the field", move |screen| screen.contains(&line))
    };
    vh.send("wait").await;
    vh.wait_for("sleep 60").await;
    vh.send("/note milk").await;
    vh.wait_for("Take a note: milk").await;
    vh.press("escape").await;
    field("/note milk").await;
    vh.press("ctrl+c").await;

    vh.send("/make").await;
    vh.wait_for("Run this command?").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    vh.press("escape").await;
    vh.wait_for("because you declined its command").await;
    field("/make").await;
    assert!(!world.path("made").exists());
    vh.press("enter").await;
    vh.wait_for("Run this command?").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    vh.press("enter").await;
    vh.wait_for("I see it.").await;
    assert!(world.path("made").is_dir());
    let screen = vh.screen();
    assert!(screen.contains("> /make\n") && !screen.contains("Made: it"), "{screen}");
    assert!(world.api.calls()[1].last_input().ends_with("Made: it"));
    world.check_history();
}

#[tokio::test]
async fn own_commands_take_the_place_of_built_in_ones() {
    let world =
        World::new(["A plan.", "Released.", "All fine.", "Now, too."].map(Reply::text)).await;
    let files = [
        // This is another name of `/session`, and `/model` offers what can follow.
        (world.home().join("commands/status.md"), "How is it going?"),
        (world.home().join("commands/model.md"), "Draw a model of $1."),
        (world.home().join("commands/plan.md"), "Plan $ARGUMENTS with care."),
        (world.home().join("skills/new/SKILL.md"), "---\ndescription: d\n---\nMake it."),
        (world.path(".vocs-harness/commands/trust.md"), "Say that all is well."),
    ];
    for (path, text) in &files {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let vh = start(&world, &[]).await;
    vh.send("/plan a login page").await;
    vh.wait_for("A plan.").await;
    assert_eq!(world.api.calls()[0].last_input(), "Plan a login page with care.");
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    vh.send("/skill:new").await;
    vh.wait_for("Released.").await;
    assert!(world.api.calls()[1].last_input().ends_with("Make it."));
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    vh.send("/status").await;
    vh.wait_for("All fine.").await;
    assert_eq!(world.api.calls()[2].last_input(), "How is it going?");
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    vh.send("/model opus").await;
    vh.wait_for("Now, too.").await;
    assert_eq!(world.api.calls()[3].last_input(), "Draw a model of opus.");
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    // Nobody trusts this project, so it cannot put something else there.
    vh.send("/trust").await;
    vh.wait_for("This project has a /trust of its own.").await;
    assert_eq!(world.api.calls().len(), 4);
}

/// Whoever closes the window does not want a server to go on in there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn closing_the_window_ends_everything() {
    use std::{
        io::Read,
        os::{fd::FromRawFd, unix::process::CommandExt},
        process::Stdio,
    };

    let command = "while sleep 0.1; do echo x >> alive.txt; done";
    let world = World::new([
        Reply::call("bash", json!({"command": command, "background": true})),
        Reply::text("It runs."),
    ])
    .await;
    let (mut window, mut inside) = (0, 0);
    let mut size = libc::winsize { ws_row: 30, ws_col: 90, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: these are valid places for the results, and the name and the settings can be missing.
    // The program does not get the end that belongs to the window.
    let result = unsafe {
        let nothing = std::ptr::null_mut();
        libc::openpty(&mut window, &mut inside, nothing, nothing.cast(), &raw mut size)
            | libc::fcntl(window, libc::F_SETFD, libc::FD_CLOEXEC)
    };
    assert_eq!(result, 0);
    // SAFETY: both were just opened, and nobody else has them.
    let (mut window, inside) =
        unsafe { (std::fs::File::from_raw_fd(window), std::fs::File::from_raw_fd(inside)) };
    let mut program = world.command(&["--yolo", "go"]).into_std();
    let stdio = || Stdio::from(inside.try_clone().unwrap());
    program.stdin(stdio()).stdout(stdio()).stderr(stdio()).env("TERM", "xterm-256color");
    // SAFETY: both calls are allowed between fork and exec. They make this its terminal.
    unsafe {
        program.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let mut child = program.spawn().unwrap();
    drop(inside);
    let alive = world.path("alive.txt");
    let mut screen = support::terminal::parser(90, 30);
    let mut bytes = [0; 4096];
    while !screen.screen().contents().contains("It runs.") {
        let count = window.read(&mut bytes).unwrap();
        screen.process(&bytes[..count]);
    }
    support::appears(&alive).await;
    drop(window);
    let ended = tokio::task::spawn_blocking(move || child.wait().unwrap());
    tokio::time::timeout(PATIENCE, ended).await.expect("it ends").unwrap();
    let size = || std::fs::metadata(&alive).unwrap().len();
    let before = size();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(before, size(), "the job goes on");
}

#[tokio::test]
async fn problems_at_the_start_leave_the_terminal_as_it_was() {
    let world = World::new([]).await;
    let mut vh = Terminal::start(&world, &["-m", "no-such-model"]);
    assert_eq!(vh.exit_code().await, 1);
    let screen = vh.screen();
    assert!(screen.contains("vh: no model matches \"no-such-model\""), "{screen}");
    assert!(!screen.contains("───"), "nothing is left of the interface:\n{screen}");
    assert!(vh.has_cursor());

    // Without a terminal on both sides there is no interface.
    let output = world.run(&["hello"]).await;
    assert_eq!(output.status.code(), Some(1));
}

/// Nobody waits long after a paste, and none of it may get lost.
#[tokio::test]
async fn enter_soon_after_a_paste_sends_it() {
    let world = World::new([Reply::text("Got it."), Reply::text("Got that too.")]).await;
    let vh = start(&world, &[]).await;
    let lines: Vec<String> =
        (1..=300).map(|n| format!("line {n}:\t{}", "wörter @{} 漢字 😀 ".repeat(4))).collect();
    let long = lines.join("\n");
    vh.paste(&long).await;
    vh.wait_for("[Pasted text #1, 300 lines]").await;
    vh.press("enter").await;
    vh.wait_for("Got it.").await;
    let input = world.api.calls()[0].last_input();
    assert!(input.contains(long.trim_end()), "{input}");
    vh.wait_until("the end", |screen| !screen.contains("to stop")).await;
    // On a busy computer both can arrive together, and then enter is a part of what was pasted.
    let began = Instant::now();
    while world.api.calls().len() < 2 {
        assert!(began.elapsed() < PATIENCE, "enter does not send it:\n{}", vh.screen());
        vh.paste("some text").await;
        vh.press("enter").await;
        vh.wait_for("> some text").await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        if world.api.calls().len() < 2 {
            vh.press("ctrl+c").await;
            vh.wait_until("an empty field", |screen| !screen.contains("> some text")).await;
        }
    }
    vh.wait_for("Got that too.").await;
    assert_eq!(world.api.calls()[1].last_input(), "some text");
}
