use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Instant;

use super::*;

/// A move as the shared engine sees it, for an executor that isn't
/// Radarr/Sonarr.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TestEntry {
    pub name: String,
    pub dest: String,
    pub size: i64,
    pub phase: usize,
    pub ceiling: f64,
}

impl Entry for TestEntry {
    fn title(&self) -> &str {
        &self.name
    }

    fn size_bytes(&self) -> i64 {
        self.size
    }

    fn destination(&self) -> &str {
        &self.dest
    }

    fn phase(&self) -> usize {
        self.phase
    }

    fn max_used_percent(&self) -> f64 {
        self.ceiling
    }
}

fn entry(name: &str, dest: &str) -> TestEntry {
    TestEntry {
        name: name.into(),
        dest: dest.into(),
        ..TestEntry::default()
    }
}

fn sized(name: &str, dest: &str, size: i64) -> TestEntry {
    TestEntry {
        size,
        ..entry(name, dest)
    }
}

fn phased(name: &str, dest: &str, phase: usize) -> TestEntry {
    TestEntry {
        phase,
        ..entry(name, dest)
    }
}

type Step<R> = Box<dyn Fn(&str) -> R + Send + Sync>;

/// An app that lands every move on its first confirmation, unless told
/// otherwise.
struct App {
    /// "start x" and "land x", in order.
    log: Mutex<Vec<String>>,
    /// Moves that don't land until released.
    held: Mutex<HashSet<&'static str>>,
    request: Step<Result<(), RequestError>>,
    confirm: Step<Option<Landing>>,
    record: Step<anyhow::Result<()>>,
}

impl Default for App {
    fn default() -> Self {
        App {
            log: Mutex::default(),
            held: Mutex::default(),
            request: Box::new(|_| Ok(())),
            confirm: Box::new(|_| None),
            record: Box::new(|_| Ok(())),
        }
    }
}

impl App {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn release(&self, name: &str) {
        self.held.lock().unwrap().remove(name);
    }

    #[track_caller]
    fn wait_for(&self, line: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.log().iter().any(|l| l == line) {
            assert!(Instant::now() < deadline, "no {line:?} in {:?}", self.log());
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Executor<TestEntry> for Arc<App> {
    fn request(&self, e: &TestEntry) -> Result<(), RequestError> {
        (self.request)(&e.name)?;
        self.log.lock().unwrap().push(format!("start {}", e.name));
        Ok(())
    }

    fn confirm_landed(&self, e: &TestEntry) -> Landing {
        if let Some(landing) = (self.confirm)(&e.name) {
            return landing;
        }
        if self.held.lock().unwrap().contains(e.name.as_str()) {
            return Landing::Unconfirmed(anyhow!("held"));
        }
        self.log.lock().unwrap().push(format!("land {}", e.name));
        Landing::Landed(format!("{}/{}", e.dest, e.name))
    }

    fn landed(&self, e: &TestEntry, _: &str) -> (bool, anyhow::Result<()>) {
        (false, (self.record)(&e.name))
    }
}

/// Settling that takes no time, on an empty terabyte.
fn fast() -> Options {
    Options {
        settle_check_interval: Duration::from_millis(1),
        settle_stable_checks: 1,
        settle_max_wait: Duration::from_secs(10),
        stat: usage_of(0, 1 << 40),
        ..Options::default()
    }
}

fn usage_of(used_bytes: u64, free_bytes: u64) -> Arc<StatFn> {
    Arc::new(move |_| {
        Ok(Usage {
            total_bytes: used_bytes + free_bytes,
            used_bytes,
            free_bytes,
            ..Usage::default()
        })
    })
}

fn start(app: &Arc<App>, entries: &[TestEntry], options: Options) -> Arc<RunProgress<TestEntry>> {
    run(Arc::clone(app), entries, &BTreeMap::new(), options)
}

fn finish(
    app: App,
    entries: &[TestEntry],
    options: Options,
) -> (Vec<String>, RunSnapshot<TestEntry>) {
    let app = Arc::new(app);
    let done = start(&app, entries, options).wait();
    (app.log(), done)
}

fn holding<const N: usize>(names: [&'static str; N]) -> Arc<App> {
    Arc::new(App {
        held: Mutex::new(HashSet::from(names)),
        ..App::default()
    })
}

/// The core safety property this module exists for: two items destined for
/// different tier paths that are really the same physical volume must never be
/// moved concurrently, while items on a genuinely different volume proceed
/// without waiting for it.
#[test]
fn one_move_at_a_time_per_volume() {
    let app = holding(["a1"]);
    let entries = [
        entry("a1", "/volA/movies"),
        entry("a2", "/volA/tv"),
        entry("b", "/volB"),
    ];
    let volume_of = BTreeMap::from([
        ("/volA/movies".into(), 1),
        ("/volA/tv".into(), 1),
        ("/volB".into(), 2),
    ]);
    let progress = run(Arc::clone(&app), &entries, &volume_of, fast());
    app.wait_for("start a1");
    app.wait_for("land b");
    let snapshot = progress.snapshot();
    assert_eq!(snapshot.entries[0].status, MoveStatus::Moving);
    assert_eq!(snapshot.entries[1].status, MoveStatus::Pending);
    assert!(!snapshot.done);
    app.release("a1");
    let done = progress.wait();
    assert!(done.done && !done.finished.is_zero());
    assert_eq!(done.moved().count(), 3);
    let log = app.log();
    let position = |line| log.iter().position(|l| l == line).unwrap();
    assert!(position("land a1") < position("start a2"), "{log:?}");
}

/// A later phase never starts until every earlier one has landed - even on
/// entirely different volumes - so a move that only became possible because an
/// earlier one freed space runs after that happened for real, not just on paper.
#[test]
fn phases_run_strictly_in_order() {
    let app = holding(["p0", "p1"]);
    // Out of order, with a gap: phases needn't be consecutive.
    let entries = [
        phased("p2", "/c", 7),
        phased("p1", "/b", 1),
        phased("p0", "/a", 0),
    ];
    let progress = start(&app, &entries, fast());
    app.wait_for("start p0");
    thread::sleep(Duration::from_millis(20));
    assert_eq!(app.log(), ["start p0"]);
    app.release("p0");
    app.wait_for("start p1");
    thread::sleep(Duration::from_millis(20));
    assert_eq!(app.log(), ["start p0", "land p0", "start p1"]);
    app.release("p1");
    progress.wait();
    assert_eq!(app.log()[3..], ["land p1", "start p2", "land p2"]);
}

/// A serial run never has two moves in flight, even bound for different volumes,
/// and runs them in plan order.
#[test]
fn a_serial_run_moves_one_at_a_time() {
    let options = Options {
        serial: true,
        ..fast()
    };
    let entries = [entry("a", "/1"), entry("b", "/2"), entry("c", "/3")];
    let (log, done) = finish(App::default(), &entries, options);
    assert_eq!(
        log,
        [
            "start a", "land a", "start b", "land b", "start c", "land c"
        ]
    );
    assert_eq!(done.entries[1].landed_path.as_deref(), Some("/2/b"));
}

/// Waiting for an earlier phase to finish is not enough: every physical move in
/// it must land, because a later phase may only fit after the earlier moves
/// change the real disk usage.
#[test]
fn a_failed_phase_blocks_later_ones() {
    let app = App {
        request: Box::new(|name| match name {
            "a" => Err(RequestError::Rejected(anyhow!("refused"))),
            _ => Ok(()),
        }),
        ..App::default()
    };
    let entries = [
        phased("a", "/a", 0),
        phased("b", "/b", 0),
        phased("c", "/c", 1),
        phased("d", "/d", 2),
    ];
    let (log, done) = finish(app, &entries, fast());
    assert_eq!(log, ["start b", "land b"]);
    let errors: Vec<&str> = done.entries.iter().map(|e| e.error.as_str()).collect();
    let blocked = "not attempted: prerequisite phase 0 failed";
    assert_eq!(errors, ["refused", "", blocked, blocked]);
    assert_eq!(done.failed().count(), 3);
}

/// A request the app refused outright can't be writing anything, so the rest of
/// the queue carries on; a request whose answer was lost may be, which stops it.
#[test]
fn only_a_refusal_leaves_the_queue_running() {
    type Wrap = fn(Error) -> RequestError;
    let cases: [(Wrap, &str); 2] = [
        (RequestError::Rejected, ""),
        (
            RequestError::Unknown,
            "not attempted: a previous move command to this destination volume may still be running",
        ),
    ];
    for (wrap, second) in cases {
        let app = App {
            request: Box::new(move |name| match name {
                "a" => Err(wrap(anyhow!("the answer"))),
                _ => Ok(()),
            }),
            ..App::default()
        };
        let (_, done) = finish(app, &[entry("a", "/seed"), entry("b", "/seed")], fast());
        assert_eq!(done.entries[0].error, "the answer");
        assert_eq!(done.entries[1].error, second);
    }
}

/// A move whose follow-up fails (relabeling, recording history) is shown failed,
/// but its capacity change happened, so the next phase still runs.
#[test]
fn a_failure_after_landing_still_counts_as_landed() {
    let app = App {
        record: Box::new(|name| match name {
            "a" => bail!("moved, but relabeling failed"),
            _ => Ok(()),
        }),
        ..App::default()
    };
    let (_, done) = finish(app, &[entry("a", "/seed"), phased("b", "/seed", 1)], fast());
    assert_eq!(done.entries[0].status, MoveStatus::Failed);
    assert_eq!(done.entries[0].landed_path.as_deref(), Some("/seed/a"));
    assert_eq!(done.entries[1].status, MoveStatus::Done);
}

/// An executor that says the move itself failed ends the wait at once instead of
/// polling until the settle deadline - whether or not a byte of it reached the
/// destination - and, the destination's state now unknown, nothing else queued
/// for it starts.
#[test]
fn a_move_that_failed_for_good_stops_waiting() {
    let app = App {
        confirm: Box::new(|_| Some(Landing::Failed(anyhow!("missingFiles")))),
        ..App::default()
    };
    let options = Options {
        settle_max_wait: Duration::from_hours(1),
        ..fast()
    };
    let entries = [sized("a", "/seed", 100), entry("b", "/seed")];
    let (log, done) = finish(app, &entries, options);
    assert_eq!(log, ["start a"]);
    assert_eq!(done.entries[0].error, "missingFiles");
    assert!(done.entries[1].error.starts_with("not attempted"));
}

#[test]
fn running_out_of_time_names_the_last_confirmation() {
    let app = || App {
        confirm: Box::new(|_| Some(Landing::Unconfirmed(anyhow!("still checking")))),
        ..App::default()
    };
    let options = Options {
        settle_max_wait: Duration::from_millis(30),
        ..fast()
    };
    let (_, done) = finish(app(), &[entry("a", "/seed")], options.clone());
    assert_eq!(
        done.entries[0].error,
        r#"move command was accepted, but landing of "a" at /seed could not be confirmed within 30ms: last confirmation failed: still checking"#
    );

    // Never worth asking: there's no confirmation failure to name.
    let options = Options {
        settle_stable_checks: 10_000,
        ..options
    };
    let (_, done) = finish(app(), &[sized("a", "/seed", 100)], options);
    let error = &done.entries[0].error;
    assert!(
        error.ends_with("could not be confirmed within 30ms"),
        "{error}"
    );
}

/// Disk usage that grew and then held still is only a hint. While the app still
/// disagrees, the count starts over rather than asking on every reading, and the
/// move lands once the app catches up.
#[test]
fn growth_the_app_disagrees_with_keeps_checking() {
    let asked = Arc::new(Mutex::new(0));
    let app = App {
        confirm: Box::new({
            let asked = Arc::clone(&asked);
            move |_| {
                let mut asked = asked.lock().unwrap();
                *asked += 1;
                (*asked < 3).then(|| Landing::Unconfirmed(anyhow!("not there")))
            }
        }),
        ..App::default()
    };
    // The first two readings are the pre-move check and the baseline; then usage
    // grows by the item's size, wobbles once, and holds.
    let read = Arc::new(Mutex::new(0));
    let options = Options {
        settle_stable_checks: 2,
        stat: Arc::new({
            let read = Arc::clone(&read);
            move |_| {
                let mut read = read.lock().unwrap();
                let used_bytes = [1000, 1000, 1050, 1100][3.min(*read)];
                *read += 1;
                Ok(Usage {
                    used_bytes,
                    free_bytes: 10_000 - used_bytes,
                    ..Usage::default()
                })
            }
        }),
        ..fast()
    };
    let (_, done) = finish(app, &[sized("a", "/cold", 100)], options);
    assert_eq!(done.moved().count(), 1);
    assert_eq!(*asked.lock().unwrap(), 3);
    // 1100 is first read at the fourth reading; each ask waits out two more.
    assert_eq!(*read.lock().unwrap(), 4 + 3 * 2);
}

#[test]
fn an_unreadable_destination_is_never_written_blind() {
    let lost = || -> Arc<StatFn> { Arc::new(|_| bail!("input/output error")) };
    let options = Options {
        stat: lost(),
        ..fast()
    };
    let (log, done) = finish(App::default(), &[sized("a", "/seed", 5)], options.clone());
    assert_eq!(log.len(), 0);
    assert_eq!(
        done.entries[0].error,
        r#"checking free space at /seed before moving "a": input/output error"#
    );

    // With no size, there's nothing to check beforehand, and the first reading is
    // the one taken after the move. With no telling when it lands, it's reported
    // failed rather than assumed done, and whatever waits for that volume stops.
    let (log, done) = finish(
        App::default(),
        &[entry("a", "/seed"), entry("b", "/seed")],
        options,
    );
    assert_eq!(log, ["start a"]);
    assert_eq!(
        done.entries[0].error,
        r#"move command was accepted, but checking destination /seed while waiting for "a" to land failed: input/output error"#
    );
    assert!(done.entries[1].error.contains("may still be running"));
}

#[test]
fn a_destination_lost_while_a_move_lands_fails_it() {
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let healthy = usage_of(0, 1 << 40);
    let options = Options {
        stat: Arc::new(move |path| {
            // Before the move, right after it, and while it lands.
            if reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 2 {
                bail!("input/output error");
            }
            healthy(path)
        }),
        ..fast()
    };
    let (log, done) = finish(App::default(), &[sized("a", "/seed", 5)], options);
    assert_eq!(log, ["start a"]);
    assert!(
        done.entries[0]
            .error
            .ends_with("to land failed: input/output error")
    );
}

#[test]
fn room_is_checked_again_before_each_move() {
    let check = |entry: TestEntry, used: u64, free: u64| {
        let options = Options {
            stat: usage_of(used, free),
            ..fast()
        };
        let (_, done) = finish(App::default(), &[entry], options);
        done.entries[0].error.clone()
    };
    let gb = 1 << 30;
    assert_eq!(check(sized("a", "/cold", 50), 40, 60), "");
    assert_eq!(
        check(sized("a", "/cold", 0), 99, 1),
        "",
        "no size to judge by"
    );
    assert_eq!(
        check(sized("a", "/cold", 50 * gb), 0, 5 << 30),
        r#"refusing to move "a" to /cold: only 5.0 GB free right now, need 50.0 GB - plan may be stale, re-run Plan"#
    );
    let capped = TestEntry {
        ceiling: 85.0,
        ..sized("a", "/hot", 10)
    };
    assert_eq!(check(capped.clone(), 60, 40), "");
    assert_eq!(
        check(capped, 80, 20),
        r#"refusing to move "a" to /hot: it would leave the destination 90.0% used, above its 85.0% hard ceiling - plan may be stale, re-run Plan"#
    );
}

/// The storage check runs before every move, not once per run: a drive that drops
/// out after the first move lands must stop the next one before the app is ever
/// asked - without undoing the first one's success.
#[test]
fn storage_lost_mid_run_stops_later_moves() {
    let checks = Mutex::new(0);
    let options = Options {
        check_storage: Some(Arc::new(move || {
            let mut checks = checks.lock().unwrap();
            *checks += 1;
            anyhow::ensure!(*checks == 1, "storage unavailable");
            Ok(())
        })),
        ..fast()
    };
    let (log, done) = finish(
        App::default(),
        &[entry("a", "/cold"), entry("b", "/cold")],
        options,
    );
    assert_eq!(log, ["start a", "land a"]);
    assert_eq!(done.entries[0].status, MoveStatus::Done);
    assert_eq!(done.entries[1].error, "storage unavailable");
}

#[test]
fn a_run_that_breaks_still_ends() {
    let app = App {
        confirm: Box::new(|_| panic!("a bug")),
        ..App::default()
    };
    let (_, done) = finish(app, &[entry("a", "/cold"), phased("b", "/cold", 1)], fast());
    assert!(done.done);
    assert!(
        done.entries
            .iter()
            .all(|e| e.error == "the run stopped unexpectedly")
    );
}

#[test]
fn real_runs_settle_over_seconds_and_read_the_real_disk() {
    let options = Options::default();
    assert_eq!(options.settle_check_interval, Duration::from_secs(5));
    assert_eq!(options.settle_stable_checks, 3);
    assert_eq!(options.settle_max_wait, Duration::from_hours(6));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    let usage = (options.stat)(path).unwrap();
    assert_eq!(usage.path, path);
    assert!(usage.total_bytes > 0);
    assert!(format!("{options:?}").contains("settle_max_wait: 21600s"));
}

#[test]
fn statuses_read_as_words() {
    use MoveStatus::{Done, Failed, Moving, Pending};
    let words = [Pending, Moving, Done, Failed].map(|s| format!("{s:<8}|"));
    assert_eq!(words, ["pending |", "moving  |", "done    |", "failed  |"]);
}
