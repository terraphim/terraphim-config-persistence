//! Real concurrent processes on one store: the test binary re-executes
//! itself to run the `#[ignore]`d child tests, as terraphim_persistence's
//! selection test does. No mocks and no in-process stand-ins.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::TempDir;
use terraphim_store::store_core::record;
use terraphim_store::{Durability, Error, ErrorKind, FileStore, Store};

const ENV_ROOT: &str = "TERRAPHIM_STORE_TEST_ROOT";
const ENV_WRITER: &str = "TERRAPHIM_STORE_TEST_WRITER";

const WRITERS: usize = 8;
const PUTS: usize = 1000;
const SHARED: usize = 4;

fn spawn_child(test: &str, envs: &[(&str, String)], stdout: Stdio) -> Child {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        test,
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .stdin(Stdio::null())
    .stdout(stdout);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.spawn().unwrap()
}

/// One writer: `PUTS` puts to each shared key and to its own key, checking
/// that it reads its own key back after every put.
#[test]
#[ignore = "child process of concurrent_processes_never_see_a_partial_value"]
fn child_writer() {
    let root = PathBuf::from(std::env::var(ENV_ROOT).expect("run by its parent"));
    let id: usize = std::env::var(ENV_WRITER).unwrap().parse().unwrap();
    let store = FileStore::new(root);
    let own = format!("private/w{id}");
    for i in 0..PUTS {
        let value = format!("w{id}-{i}");
        let shared = format!("shared/k{}", i % SHARED);
        store
            .put(&shared, value.as_bytes(), Durability::Durable)
            .unwrap();
        store
            .put(&own, value.as_bytes(), Durability::Durable)
            .unwrap();
        // Read your writes: nobody else writes this key.
        assert_eq!(store.get(&own).unwrap().unwrap().payload, value.as_bytes());
    }
}

fn parse_value(bytes: &[u8]) -> (usize, usize) {
    let text = std::str::from_utf8(bytes).expect("utf-8 value");
    let (w, i) = text
        .strip_prefix('w')
        .and_then(|t| t.split_once('-'))
        .unwrap_or_else(|| panic!("unexpected value {text:?}"));
    (w.parse().unwrap(), i.parse().unwrap())
}

/// `WRITERS` processes write the same keys while this one reads them in a
/// loop: every read is a whole value some writer wrote, never an error, and
/// each key ends at some writer's last value for it.
#[test]
fn concurrent_processes_never_see_a_partial_value() {
    let dir = TempDir::new("procs");
    let root = dir.path().join("store");
    let store = FileStore::new(&root);
    store.probe().unwrap();
    for k in 0..SHARED {
        store
            .put(
                &format!("shared/k{k}"),
                format!("w0-{k}").as_bytes(),
                Durability::Durable,
            )
            .unwrap();
    }
    let mut children: Vec<Child> = (0..WRITERS)
        .map(|id| {
            spawn_child(
                "child_writer",
                &[
                    (ENV_ROOT, root.display().to_string()),
                    (ENV_WRITER, id.to_string()),
                ],
                Stdio::null(),
            )
        })
        .collect();
    let mut reads = 0usize;
    loop {
        let done = children.iter_mut().all(|c| c.try_wait().unwrap().is_some());
        for k in 0..SHARED {
            let value = store
                .get(&format!("shared/k{k}"))
                .unwrap_or_else(|e| panic!("read {reads}: {e}"))
                .expect("a shared key always has a value");
            let (w, i) = parse_value(&value.payload);
            assert!(w < WRITERS && i < PUTS);
            assert_eq!(i % SHARED, k, "value {w}-{i} under shared/k{k}");
            reads += 1;
        }
        if done {
            break;
        }
    }
    for mut c in children {
        assert!(c.wait().unwrap().success(), "a writer failed");
    }
    for k in 0..SHARED {
        let (_, i) = parse_value(&store.get(&format!("shared/k{k}")).unwrap().unwrap().payload);
        // The last put of each writer to key k is its i = PUTS - SHARED + k.
        assert_eq!(
            i,
            PUTS - SHARED + k,
            "shared/k{k} must end at a writer's last value"
        );
    }
    for id in 0..WRITERS {
        let (w, i) = parse_value(
            &store
                .get(&format!("private/w{id}"))
                .unwrap()
                .unwrap()
                .payload,
        );
        assert_eq!((w, i), (id, PUTS - 1));
    }
    assert_eq!(
        store.sweep_older_than(Duration::ZERO).unwrap(),
        0,
        "no temp file may remain"
    );
    println!("concurrent_processes: {WRITERS} writers x {PUTS} puts, {reads} verified reads");
}

const BIG: usize = 64 << 20;
const CHUNK: usize = 1 << 20;
const ROUNDS: usize = 100;
const MIN_MID_WRITE_KILLS: usize = 50;

fn big_value(fill: u8) -> Vec<u8> {
    vec![fill; BIG]
}

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}").unwrap();
    out.flush().unwrap();
}

/// Puts a 64 MiB value in a loop, marking the start (`B n`) and end
/// (`E n`) of every put on stdout, until it is killed.
#[test]
#[ignore = "child process of sigkill_during_a_put_leaves_the_old_or_the_new_value"]
fn child_big_putter() {
    let root = PathBuf::from(std::env::var(ENV_ROOT).expect("run by its parent"));
    let store = FileStore::new(root);
    // Bounded only so clippy accepts it: the parent kills the child within seconds.
    for n in 1..=u32::MAX {
        let value = big_value((n % 251) as u8);
        say(&format!("B {n}"));
        store.put("big", &value, Durability::Durable).unwrap();
        say(&format!("E {n}"));
    }
}

/// The planted negative: the same loop, but each record is written in place
/// at the key's own path in 1 MiB chunks (`C n k` after chunk k), as a
/// store without temp file and rename would.
#[test]
#[ignore = "child process of sigkill_during_an_in_place_write_is_detected"]
fn child_in_place_writer() {
    let root = PathBuf::from(std::env::var(ENV_ROOT).expect("run by its parent"));
    let store = FileStore::new(root);
    let path = store.path_of("big").unwrap();
    // Bounded only so clippy accepts it: the parent kills the child within seconds.
    for n in 1..=u32::MAX {
        let bytes = record::encode("big", 0, &big_value((n % 251) as u8)).unwrap();
        say(&format!("B {n}"));
        let mut file = std::fs::File::create(&path).unwrap();
        for (k, chunk) in bytes.chunks(CHUNK).enumerate() {
            file.write_all(chunk).unwrap();
            say(&format!("C {n} {k}"));
        }
        drop(file);
        say(&format!("E {n}"));
    }
}

/// Runs `child` once: waits for its first `B` line, waits `delay`, kills it
/// with SIGKILL, and returns every marker line it printed.
fn run_and_kill(child: &str, root: &Path, delay: Duration) -> Vec<String> {
    let mut proc = spawn_child(
        child,
        &[(ENV_ROOT, root.display().to_string())],
        Stdio::piped(),
    );
    let mut lines = BufReader::new(proc.stdout.take().unwrap()).lines();
    let mut markers = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    for line in lines.by_ref() {
        let line = line.unwrap();
        let first = line.starts_with("B ");
        if first || line.starts_with("E ") || line.starts_with("C ") {
            markers.push(line);
        }
        if first {
            break;
        }
        assert!(Instant::now() < deadline, "the child never started a put");
    }
    std::thread::sleep(delay);
    proc.kill().unwrap(); // SIGKILL on Unix
    proc.wait().unwrap();
    for line in lines {
        let line = line.unwrap();
        if line.starts_with("B ") || line.starts_with("E ") || line.starts_with("C ") {
            markers.push(line);
        }
    }
    markers
}

/// How long one durable 64 MiB put takes on this host, so the kill delays
/// are spread over a put instead of tuned to one disk.
fn time_put(store: &FileStore) -> Duration {
    let value = big_value(1);
    let start = Instant::now();
    store.put("timing", &value, Durability::Durable).unwrap();
    let took = start.elapsed();
    store.delete("timing", Durability::Durable).unwrap();
    took
}

/// How long one in-place 64 MiB write takes on this host.
fn time_in_place_write(path: &Path) -> Duration {
    let bytes = record::encode("timing", 0, &big_value(1)).unwrap();
    let start = Instant::now();
    let mut file = std::fs::File::create(path).unwrap();
    for chunk in bytes.chunks(CHUNK) {
        file.write_all(chunk).unwrap();
    }
    drop(file);
    let took = start.elapsed();
    std::fs::remove_file(path).unwrap();
    took
}

/// Round `round`'s kill delay: a fraction of `span` that walks through it.
fn delay(round: usize, span: Duration) -> Duration {
    span.mul_f64(((round * 37) % 100) as f64 / 100.0)
}

fn check_whole(store: &FileStore) -> u8 {
    let value = store
        .get("big")
        .unwrap_or_else(|e| panic!("after a kill: {e}"))
        .expect("the value exists");
    assert_eq!(value.payload.len(), BIG, "a value of the wrong length");
    let fill = value.payload[0];
    assert!(value.payload.iter().all(|&b| b == fill), "a mixed value");
    fill
}

/// SIGKILL lands during a put in most of `ROUNDS` rounds; after every kill
/// the value is whole (the old one or the new one), and the orphaned temp
/// files are swept.
#[cfg(unix)]
#[test]
fn sigkill_during_a_put_leaves_the_old_or_the_new_value() {
    let dir = TempDir::new("kill");
    let root = dir.path().join("store");
    let store = FileStore::new(&root);
    store.probe().unwrap();
    store
        .put("big", &big_value(0), Durability::Durable)
        .unwrap();
    let span = time_put(&store);
    let mut mid_put = 0;
    for round in 0..ROUNDS {
        let markers = run_and_kill("child_big_putter", &root, delay(round, span));
        if markers.last().is_some_and(|m| m.starts_with("B ")) {
            mid_put += 1;
        }
        check_whole(&store);
        store.sweep_older_than(Duration::ZERO).unwrap();
    }
    assert_eq!(store.sweep_older_than(Duration::ZERO).unwrap(), 0);
    println!(
        "sigkill: one put takes {span:?} here; {mid_put} of {ROUNDS} kills landed mid-put; every value whole"
    );
    assert!(
        mid_put >= MIN_MID_WRITE_KILLS,
        "only {mid_put} of {ROUNDS} kills landed mid-put: the test did not exercise the window"
    );
}

/// The planted negative: with an in-place writer, a kill that lands with at
/// least two chunks still unwritten always leaves a torn file, and the
/// store reports it as corrupt.
#[cfg(unix)]
#[test]
fn sigkill_during_an_in_place_write_is_detected() {
    let dir = TempDir::new("kill-inplace");
    let root = dir.path().join("store");
    let store = FileStore::new(&root);
    store.probe().unwrap();
    store
        .put("big", &big_value(0), Durability::Durable)
        .unwrap();
    let total_chunks = record::encode("big", 0, &big_value(0))
        .unwrap()
        .len()
        .div_ceil(CHUNK);
    let span = time_in_place_write(&dir.path().join("timing"));
    let mut torn_kills = 0;
    for round in 0..ROUNDS {
        let markers = run_and_kill("child_in_place_writer", &root, delay(round, span));
        let last = markers.last().cloned().unwrap_or_default();
        // `C n k`: chunks 0..=k are written, and at most chunk k+1 after
        // the marker, so k + 3 <= total leaves at least one chunk missing.
        let certainly_torn = match last.split(' ').collect::<Vec<_>>()[..] {
            ["C", _, k] => k.parse::<usize>().unwrap() + 3 <= total_chunks,
            // `B n`: the kill may land before File::create truncates.
            _ => false,
        };
        match store.get("big") {
            Ok(Some(_)) => assert!(
                !certainly_torn,
                "round {round}: a torn file read as whole ({last})"
            ),
            Ok(None) => panic!("round {round}: the value vanished"),
            Err(Error::Corrupt { .. }) => {}
            Err(e) => panic!("round {round}: {e}"),
        }
        if certainly_torn {
            torn_kills += 1;
            assert_eq!(store.get("big").unwrap_err().kind(), ErrorKind::Corrupt);
        }
        // Restore a whole value for the next round.
        store
            .put("big", &big_value(0), Durability::Durable)
            .unwrap();
    }
    println!(
        "in-place: one write takes {span:?} here; {torn_kills} of {ROUNDS} kills left a torn file; all detected"
    );
    assert!(
        torn_kills >= MIN_MID_WRITE_KILLS,
        "only {torn_kills} of {ROUNDS} kills landed mid-write: the test did not exercise the window"
    );
}
