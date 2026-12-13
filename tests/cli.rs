//! The binary as a user runs it: a collector run for a few seconds into a
//! store of its own, and the readers asked about that store.
//!
//! The collector reads this host's /proc and /sys, without the privileges
//! exit accounting needs: what it records is what any user would see.

// The readers, and a store to read, are in the default build.
#![cfg(all(feature = "embedded", feature = "watch"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_timeless-acct");

fn timeless(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        // Nothing from the environment the tests run in.
        .env_remove("TIMELESS_ACCT_DATA")
        .env_remove("TIMELESS_ACCT_HOST")
        .output()
        .unwrap()
}

fn text(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// A directory of its own for this run of the tests, under the build's,
/// which `cargo clean` takes away.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cli-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A store a collector has written for a few seconds, once for all the
/// tests that read one. A process that ends while it runs is in it.
fn store() -> &'static Path {
    static STORE: OnceLock<PathBuf> = OnceLock::new();
    STORE.get_or_init(|| {
        let dir = scratch("store");
        let data = dir.join("data");
        let mut sleeper = Command::new("sleep").arg("2").spawn().unwrap();
        let mut collector = Command::new(BIN)
            .args(["run", "--data-dir"])
            .arg(&data)
            .args([
                "--interval",
                "1",
                "--process-interval",
                "1",
                "--flush-interval",
                "1",
                "--min-age",
                "0",
                "--no-exit-accounting",
                "--no-exec-events",
                "--host",
                "test-host",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(5));
        sleeper.wait().unwrap();
        // SAFETY: a signal to the child this test started, by its pid.
        unsafe {
            libc::kill(collector.id() as libc::pid_t, libc::SIGINT);
        }
        let started = Instant::now();
        let status = collector.wait().unwrap();
        assert!(
            status.success(),
            "the collector did not stop cleanly: {status}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        data
    })
}

#[test]
fn it_says_its_version() {
    let (out, _) = text(&timeless(&["--version"]));
    assert_eq!(
        out.trim(),
        format!("timeless-acct {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn top_reads_the_processes_of_a_moment_the_store_holds() {
    let dir = store().to_str().unwrap().to_string();
    let output = timeless(&["top", "--data-dir", &dir, "-n", "5"]);
    let (out, err) = text(&output);
    assert!(output.status.success(), "{err}");
    assert!(out.contains("processes)"), "{out}");
    assert!(out.contains("COMMAND"), "{out}");
}

#[test]
fn exits_has_the_process_that_ended_while_it_ran() {
    let dir = store().to_str().unwrap().to_string();
    let output = timeless(&[
        "exits",
        "--data-dir",
        &dir,
        "--since",
        "-10m",
        "--comm",
        "sleep",
    ]);
    let (out, err) = text(&output);
    assert!(output.status.success(), "{err}");
    assert!(out.contains("sleep 2"), "{out}{err}");
    let output = timeless(&["exits", "--data-dir", &dir, "--since", "-10m", "--summary"]);
    assert!(output.status.success());
    assert!(text(&output).0.contains("COUNT"));
}

#[test]
fn trees_says_why_a_store_without_exit_accounting_has_no_jobs() {
    // Jobs are made from the kernel's exit records, which take a
    // privilege these tests do not have.
    let dir = store().to_str().unwrap().to_string();
    let output = timeless(&[
        "trees",
        "--data-dir",
        &dir,
        "--since",
        "-10m",
        "--min-processes",
        "1",
    ]);
    let (out, err) = text(&output);
    assert!(output.status.success(), "{err}");
    assert!(out.starts_with("(none)"), "{out}");
    assert!(err.contains("read from"), "{err}");
}

#[test]
fn watch_draws_a_moment_as_text() {
    let dir = store().to_str().unwrap().to_string();
    let output = timeless(&[
        "watch",
        "--data-dir",
        &dir,
        "--at",
        "-3s",
        "--print",
        "120x30",
    ]);
    let (out, err) = text(&output);
    assert!(output.status.success(), "{err}");
    assert!(out.contains("load"), "{out}");
}

#[test]
fn a_time_that_is_not_one_is_refused_naming_its_flag() {
    let dir = store().to_str().unwrap().to_string();
    let output = timeless(&["exits", "--data-dir", &dir, "--since", "1430"]);
    let (_, err) = text(&output);
    assert!(!output.status.success());
    assert!(err.contains("--since") && err.contains("1430"), "{err}");
}

#[test]
fn a_directory_that_holds_no_store_is_said_not_to() {
    let empty = scratch("empty");
    let output = timeless(&["top", "--data-dir", empty.to_str().unwrap()]);
    let (_, err) = text(&output);
    assert!(!output.status.success());
    assert!(err.contains("does not exist"), "{err}");
}

#[test]
fn once_prints_what_would_be_stored() {
    let output = timeless(&["once", "--wait", "0.2", "--host", "test-host"]);
    let (out, err) = text(&output);
    assert!(output.status.success(), "{err}");
    assert!(out.contains("sys_load1"), "{out}");
    assert!(out.contains("test-host"), "{out}");
}

/// A feed, asked each line in turn, and what it said: every line of it,
/// up to when its input was closed and it ended.
///
/// Lines that are waiting are answered together, as one reading: each is
/// asked only once the one before it has been answered (a reading with its
/// `seq`, or for a line without one, whatever comes next), and then a
/// refresh is let go by, so that what is said at every refresh is seen.
/// How long a reading takes is the host's: a debug build on a host of
/// thousands of processes takes more than a second.
fn feed(data_dir: &Path, asked: &[&str]) -> Vec<serde_json::Value> {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::mpsc;
    const ANSWER: Duration = Duration::from_secs(30);
    let mut child = Command::new(BIN)
        .args(["feed", "--refresh", "1", "--data-dir"])
        .arg(data_dir)
        .env_remove("TIMELESS_ACCT_HOST")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let (lines, said_line) = mpsc::channel::<serde_json::Value>();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = serde_json::from_str(&line.unwrap()).unwrap();
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let mut said = Vec::new();
    // The first reading, before anything is asked.
    said.push(said_line.recv_timeout(ANSWER).expect("no first reading"));
    for line in asked {
        writeln!(input, "{line}").unwrap();
        let seq = serde_json::from_str::<serde_json::Value>(line).unwrap()["seq"].as_u64();
        loop {
            let next = said_line
                .recv_timeout(ANSWER)
                .unwrap_or_else(|_| panic!("no answer to {line}; said {said:?}"));
            let answered = match seq {
                Some(seq) => next["type"] == "reading" && next["seq"] == seq,
                None => true,
            };
            said.push(next);
            if answered {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(1400));
    }
    drop(input);
    let status = child.wait().unwrap();
    reader.join().unwrap();
    said.extend(said_line.try_iter());
    assert!(status.success());
    said
}

#[test]
fn feed_goes_back_and_comes_to_now_again() {
    let said = feed(
        store(),
        &[
            r#"{"seq":1,"shift":-1}"#,
            r#"{"seq":2,"tab":"units"}"#,
            r#"{"seq":3,"at":null,"tab":"exits","filter":"sleep"}"#,
            r#"{"tab":"nothing"}"#,
        ],
    );
    let of = |seq: u64| said.iter().find(|line| line["seq"] == seq).unwrap();

    let first = &said[0];
    assert_eq!(first["live"], true, "{first}");
    assert_eq!(first["store"]["recording"], false);
    assert!(first["system"]["mem_total"].as_f64().unwrap() > 0.0);
    assert!(!first["timeline"]["points"].as_array().unwrap().is_empty());

    let back = of(1);
    assert_eq!(back["live"], false, "{back}");
    assert_eq!(back["at"], back["store"]["last"]);
    assert!(!back["rows"].as_array().unwrap().is_empty(), "{back}");

    // A moment in the past is said once, and not again at every refresh.
    assert_eq!(of(2)["live"], false);
    assert_eq!(said.iter().filter(|line| line["seq"] == 2).count(), 1);

    let exits = of(3);
    assert_eq!(exits["live"], true);
    assert_eq!(exits["complete"], true);
    assert_eq!(exits["rows"][0]["comm"], "sleep", "{exits}");
    let refused = said.iter().find(|line| line["type"] == "refused").unwrap();
    assert!(refused["error"].as_str().unwrap().contains("tab"));
}

#[test]
fn feed_has_now_without_a_store_and_says_there_is_none() {
    let said = feed(&scratch("feed-empty"), &[r#"{"seq":1,"shift":-60}"#]);
    let last = said.last().unwrap();
    assert_eq!(last["seq"], 1);
    assert_eq!(last["live"], true, "{last}");
    assert!(!last["rows"].as_array().unwrap().is_empty());
    let missing = last["store"]["missing"].as_str().unwrap();
    assert!(missing.contains("does not exist"), "{missing}");
}
