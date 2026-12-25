use super::*;
use serde_json::json;
use std::io::Write;
use tempfile::TempDir;

fn write(path: PathBuf, lines: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
}

fn user(text: &str, stamp: &str) -> Value {
    json!({"type": "user", "timestamp": stamp, "message": {"role": "user", "content": text}})
}

fn with(mut line: Value, key: &str, value: Value) -> Value {
    line[key] = value;
    line
}

fn run(home: &TempDir, regex: &str, change: impl FnOnce(&mut Query)) -> Vec<Message> {
    let mut query = Query::new(regex, false).unwrap();
    change(&mut query);
    search(&query, home.path()).unwrap()
}

fn sessions(found: &[Message]) -> Vec<&str> {
    found.iter().map(|each| each.session.as_str()).collect()
}

#[test]
fn a_mid_turn_message_prints_once_and_newest_first() {
    let home = TempDir::new().unwrap();
    let folder = home.path().join(".claude/projects/-proj");
    let queued = json!({"type": "attachment", "timestamp": "2026-12-14T20:25:00.000Z", "attachment": {
        "type": "queued_command", "prompt": "the knots?", "origin": {"kind": "human"}, "timestamp": "2026-12-14T20:24:50.000Z"}});
    let enqueue = json!({"type": "queue-operation", "operation": "enqueue", "timestamp": "2026-12-14T20:24:40.000Z", "content": "the knots?"});
    write(folder.join("a.jsonl"), &[json!({"type": "agent-name", "agentName": "estimator", "sessionId": "sess-a"}), enqueue, queued]);
    write(folder.join("b.jsonl"), &[user("fixed knots per seat", "2026-12-06T04:23:00.000Z")]);
    let found: Vec<_> = run(&home, "knots", |_| ()).into_iter().map(|each| (each.raw.when.to_string(), each.session, each.name, each.line)).collect();
    assert_eq!(found, [
        ("2026-12-14T20:24:40Z".to_owned(), "sess-a".to_owned(), "estimator".to_owned(), 2),
        ("2026-12-06T04:23:00Z".to_owned(), "b".to_owned(), String::new(), 1),
    ]);
}

#[test]
fn a_resumed_session_copy_prints_once() {
    let home = TempDir::new().unwrap();
    for name in ["first", "resumed"] {
        write(home.path().join(format!(".claude/projects/-proj/{name}.jsonl")), &[user("copy me", "2026-12-14T01:00:00.000Z")]);
    }
    assert_eq!(run(&home, "copy me", |_| ()).len(), 1);
}

#[test]
fn machine_messages_stay_out_unless_asked() {
    let home = TempDir::new().unwrap();
    write(home.path().join(".claude/projects/-proj/a.jsonl"), &[
        with(user("note: marker", "2026-12-14T01:00:00.000Z"), "origin", json!({"kind": "task-notification"})),
        user("Another Claude session sent a message: marker", "2026-12-14T01:01:00.000Z"),
        with(user("This session is being continued marker", "2026-12-14T01:02:00.000Z"), "isCompactSummary", json!(true)),
        with(user("typed marker", "2026-12-14T01:03:00.000Z"), "origin", json!({"kind": "human"})),
        with(user("sidechain marker", "2026-12-14T01:04:00.000Z"), "isSidechain", json!(true)),
        json!({"type": "user", "timestamp": "2026-12-14T01:05:00.000Z", "message": {"role": "user", "content": [{"type": "tool_result", "content": "marker"}]}}),
    ]);
    let found = run(&home, "marker", |_| ());
    assert_eq!(found.iter().map(|each| each.raw.text.as_str()).collect::<Vec<_>>(), ["typed marker"]);
    assert_eq!(run(&home, "marker", |query| query.include_machine = true).len(), 4);
}

#[test]
fn filters_by_role_time_and_case() {
    let home = TempDir::new().unwrap();
    let reply = json!({"type": "assistant", "timestamp": "2026-12-14T02:00:00.000Z", "message": {"content": [
        {"type": "thinking", "thinking": "x"}, {"type": "text", "text": "Answer about Widgets"}]}});
    write(home.path().join(".claude/projects/-proj/a.jsonl"), &[user("ask about widgets", "2026-12-14T01:00:00.000Z"), reply, user("old widgets", "2026-11-01T01:00:00.000Z")]);
    let cut = Some(parse_moment("2026-12-01").unwrap());
    assert_eq!(run(&home, "widgets", |_| ()).len(), 3);
    assert!(run(&home, "widgets", |query| query.user_only = true).iter().all(|each| each.raw.role == Role::User));
    assert_eq!(search(&Query::new("widgets", true).unwrap(), home.path()).unwrap().len(), 2);
    assert_eq!(run(&home, "widgets", |query| query.since = cut).len(), 2);
    assert_eq!(run(&home, "widgets", |query| query.before = cut).len(), 1);
}

#[test]
fn a_moment_is_relative_local_or_zoned() {
    assert!(parse_moment("2h").unwrap() < Timestamp::now());
    assert_eq!(parse_moment("2026-12-01T00:00:00+01:00").unwrap().to_string(), "2026-11-30T23:00:00Z");
    assert_eq!(parse_moment("2026-12-01").unwrap(), parse_moment("2026-12-01T00:00:00").unwrap());
    assert!(["", "d", "-2d", "soon", "2w"].iter().all(|text| parse_moment(text).is_err()));
}

#[test]
fn the_project_filter_covers_worktrees_and_other_sources() {
    let home = TempDir::new().unwrap();
    let project = home.path().join("Projects/alpha");
    let claude = |suffix: &str, name: &str| home.path().join(".claude/projects").join(folder_prefix(Source::Claude, &project, home.path()) + suffix).join(name);
    write(claude("", "a.jsonl"), &[user("shared term", "2026-12-14T01:00:00.000Z")]);
    write(claude("--worktrees-x", "b.jsonl"), &[user("shared term", "2026-12-14T01:01:00.000Z")]);
    write(home.path().join(".claude/projects/-elsewhere/c.jsonl"), &[user("shared term", "2026-12-14T01:02:00.000Z")]);
    let omp = home.path().join(".omp/agent/sessions").join(folder_prefix(Source::Omp, &project, home.path()) + "-.worktrees-y/2026_sid.jsonl");
    write(omp, &[
        json!({"type": "title", "title": "omp title"}), json!({"type": "session", "id": "omp-id", "cwd": project.join(".worktrees/y")}),
        json!({"type": "message", "timestamp": "2026-12-14T01:03:00.000Z", "message": {"role": "user", "content": [{"type": "text", "text": "shared term"}]}}),
    ]);
    let codex = |id: &str, folder: &Path, stamp: &str| [
        json!({"type": "session_meta", "payload": {"id": id, "cwd": folder, "source": "exec"}}),
        json!({"type": "response_item", "timestamp": stamp, "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "shared term"}]}}),
    ];
    write(home.path().join(".codex/sessions/2026/12/14/rollout.jsonl"), &codex("cx", &project, "2026-12-14T01:04:00.000Z"));
    write(home.path().join(".codex/sessions/2026/12/14/other.jsonl"), &codex("far", &home.path().join("Projects/beta"), "2026-12-14T01:05:00.000Z"));
    let folder = Some(project.clone());
    assert_eq!(sessions(&run(&home, "shared term", |query| (query.folder, query.include_machine) = (folder.clone(), true))), ["cx", "omp-id", "b", "a"]);
    assert_eq!(sessions(&run(&home, "shared term", |query| query.folder = folder)), ["omp-id", "b", "a"]);
    assert_eq!(run(&home, "shared term", |query| query.include_machine = true).len(), 6);
    assert_eq!(project_root(&project.join(".worktrees/y/sub")), project);
}

#[test]
fn a_match_prints_its_surroundings_and_its_reply() {
    let home = TempDir::new().unwrap();
    let reply = json!({"type": "assistant", "timestamp": "2026-12-14T01:00:05.000Z", "message": {"content": [{"type": "text", "text": "done"}]}});
    write(home.path().join(".claude/projects/-proj/a.jsonl"), &[user(&format!("{}né\nedle{}", "é".repeat(300), "y".repeat(300)), "2026-12-14T01:00:00.000Z"), reply]);
    let found = run(&home, r"né\sedle", |_| ());
    assert_eq!(around(&found[0].raw.text, &Regex::new(r"né\sedle").unwrap(), 3), "…ééé".to_owned() + "né ⏎ edle" + "yyy…");
    assert_eq!(reply_after(&found[0], home.path()).unwrap(), Some((2, "done".to_owned())));
    assert_eq!(reply_after(&run(&home, "done", |_| ())[0], home.path()).unwrap(), None);
}

#[test]
fn a_pattern_finds_text_that_json_spells_differently() {
    let home = TempDir::new().unwrap();
    write(home.path().join(".claude/projects/-proj/a.jsonl"), &[user("say \"hi\"\nthen C:\\dir", "2026-12-14T01:00:00.000Z")]);
    for regex in ["^say", "dir$", "\"hi\"", r"hi\W+then", r"C:\\dir", r"\bthen\b", "."] {
        assert_eq!(run(&home, regex, |_| ()).len(), 1, "{regex}");
    }
}

#[test]
fn a_pattern_matches_joined_text_blocks() {
    let home = TempDir::new().unwrap();
    let message = json!({"type": "user", "timestamp": "2026-12-14T01:00:00.000Z", "message": {"content": [
        {"type": "text", "text": "hello"}, {"type": "text", "text": "world"}
    ]}});
    write(home.path().join(".claude/projects/-proj/a.jsonl"), &[message]);
    assert_eq!(run(&home, "(?s)hello.world", |_| ()).len(), 1);
}

#[test]
fn a_literal_matches_unicode_escapes_in_json() {
    let home = TempDir::new().unwrap();
    let path = home.path().join(".claude/projects/-proj/a.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, r#"{"type":"user","timestamp":"2026-12-14T01:00:00Z","message":{"content":"caf\u00e9"}}"#).unwrap();
    assert_eq!(run(&home, "café", |_| ()).len(), 1);
}

#[test]
fn a_transcript_that_shrinks_during_the_search_ends_the_lines() {
    let home = TempDir::new().unwrap();
    let path = home.path().join("a.jsonl");
    std::fs::write(&path, "line\n".repeat(200_000)).unwrap();
    let mut lines = TranscriptLines::open(&path).unwrap().unwrap();
    assert_eq!(lines.next().unwrap(), Some(TranscriptLine { number: 1, bytes: b"line" }));
    File::create(&path).unwrap();
    let mut remaining = 0;
    while lines.next().unwrap().is_some() {
        remaining += 1;
    }
    assert!(remaining < 199_999);
    assert!(TranscriptLines::open(&home.path().join("gone.jsonl")).unwrap().is_none());
}

#[test]
fn transcript_lines_reuse_their_buffer_and_keep_a_final_unterminated_line() {
    let home = TempDir::new().unwrap();
    let path = home.path().join("a.jsonl");
    std::fs::write(&path, "first\n\nthird").unwrap();
    let mut lines = TranscriptLines::open(&path).unwrap().unwrap();
    let first = lines.next().unwrap().unwrap();
    assert_eq!(first, TranscriptLine { number: 1, bytes: b"first" });
    let line_buffer = first.bytes.as_ptr();
    assert_eq!(lines.next().unwrap(), Some(TranscriptLine { number: 2, bytes: b"" }));
    let third = lines.next().unwrap().unwrap();
    assert_eq!(third, TranscriptLine { number: 3, bytes: b"third" });
    assert_eq!(third.bytes.as_ptr(), line_buffer);
    assert!(lines.next().unwrap().is_none());
}

#[test]
fn transcript_lines_stop_at_the_original_file_length() {
    let home = TempDir::new().unwrap();
    let path = home.path().join("a.jsonl");
    std::fs::write(&path, "first\n").unwrap();
    let mut lines = TranscriptLines::open(&path).unwrap().unwrap();
    std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"later\n").unwrap();
    assert_eq!(lines.next().unwrap(), Some(TranscriptLine { number: 1, bytes: b"first" }));
    assert!(lines.next().unwrap().is_none());
}

#[test]
fn a_transcript_read_error_reports_the_path() {
    let home = TempDir::new().unwrap();
    let path = home.path().join(".claude/projects/-proj/unreadable.jsonl");
    std::fs::create_dir_all(&path).unwrap();
    let error = search(&Query::new("needle", false).unwrap(), home.path()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
    assert!(error.to_string().contains(path.to_str().unwrap()));
}

#[test]
fn a_line_without_a_message_gives_none() {
    let stamp = "2026-12-14T01:00:00.000Z";
    for line in [
        json!({"type": "user"}), json!({"type": "user", "timestamp": "not a time", "message": {"content": "x"}}),
        json!({"type": "user", "timestamp": stamp, "message": {"content": []}}), json!({"type": "summary", "timestamp": stamp}),
        json!({"type": "attachment", "timestamp": stamp, "attachment": {"type": "queued_command"}}),
        json!({"type": "queue-operation", "operation": "remove", "timestamp": stamp, "content": "x"}),
    ] {
        assert!(message(Source::Claude, line.to_string().as_bytes()).is_none(), "{line}");
    }
    let tool = json!({"type": "message", "timestamp": stamp, "message": {"role": "tool", "content": "x"}});
    assert!(message(Source::Omp, tool.to_string().as_bytes()).is_none());
    assert!(message(Source::Codex, b"{broken").is_none());
}
