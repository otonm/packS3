use super::ProblemKind::{Damaged, Missing};
use super::*;
use std::io::Write;
use std::net::TcpStream;
use store::RealFs;
use testkit::SimFs;

const SMALL: Pattern = Pattern {
    record_len: 8192,
    per_file: 3,
};

fn write_all(fs: &impl Vfs, run: u64, count: u64) -> Vec<Ack> {
    let mut acks = Vec::new();
    write_records(fs, SMALL, run, Some(count), &mut |number| {
        acks.push(Ack { run, number });
        Ok(())
    })
    .unwrap();
    acks
}

#[test]
fn intact_records_verify() {
    let dir = tempfile::tempdir().unwrap();
    let fs = RealFs::new(dir.path());
    let mut acks = write_all(&fs, 1, 7);
    acks.extend(write_all(&fs, 2, 2));
    assert_eq!(acks.len(), 9);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 4);
    assert_eq!(verify(&fs, SMALL, &acks).unwrap(), []);
}

#[test]
fn verify_reports_missing_torn_and_altered_records() {
    let dir = tempfile::tempdir().unwrap();
    let fs = RealFs::new(dir.path());
    let acks = write_all(&fs, 1, 9);
    let name = |file| dir.path().join(file_name(1, file));

    // Records 0-2, 3-5 and 6-8 are in files 0, 1 and 2.
    let mut first = std::fs::read(name(0)).unwrap();
    first[8192 + 5000] ^= 1;
    first[2 * 8192 + 4096..].fill(0);
    std::fs::write(name(0), first).unwrap();
    std::fs::remove_file(name(1)).unwrap();
    let third = std::fs::read(name(2)).unwrap();
    // Record 7 holds an intact copy of record 6; record 8 is cut off.
    let copied = [
        &third[..8192],
        &third[..8192],
        &third[2 * 8192..2 * 8192 + 100],
    ]
    .concat();
    std::fs::write(name(2), copied).unwrap();

    let found = verify(&fs, SMALL, &acks).unwrap();
    let found: Vec<_> = found.iter().map(|p| (p.ack.number, p.kind)).collect();
    assert_eq!(
        found,
        [
            (1, Damaged),
            (2, Damaged),
            (3, Missing),
            (4, Missing),
            (5, Missing),
            (7, Damaged),
            (8, Missing)
        ]
    );
}

#[test]
fn reported_records_survive_a_crash_at_any_moment() {
    for stop in 0..40 {
        let fs = SimFs::new(&[""], stop);
        fs.stop_after(stop);
        let mut acks = Vec::new();
        let result = write_records(&fs, SMALL, 1, None, &mut |number| {
            acks.push(Ack { run: 1, number });
            Ok(())
        });
        assert!(result.is_err());
        for seed in 0..20 {
            let found = verify(&fs.crash(seed), SMALL, &acks).unwrap();
            assert_eq!(found, [], "stop {stop}, seed {seed}");
        }
        if stop == 39 {
            assert!(acks.len() > 9, "the test must reach several files");
        }
    }
}

#[test]
fn log_parser_ignores_an_unfinished_line() {
    let acks = parse_log("1 0\n1 1\n1 12").unwrap();
    assert_eq!(acks, [Ack { run: 1, number: 0 }, Ack { run: 1, number: 1 }]);
    assert!(parse_log("1 0\nhello\n").is_err());
}

#[test]
fn collector_logs_complete_lines_from_several_writers() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn({
        let log = log.clone();
        move || collect(&listener, &log)
    });
    for run in [1, 2] {
        let mut writer = TcpStream::connect(addr).unwrap();
        writer
            .write_all(format!("{run} 0\n{run} 1\n{run} 2").as_bytes())
            .unwrap();
    }
    let expected = ["1 0", "1 1", "2 0", "2 1"];
    for _ in 0..200 {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let mut lines: Vec<_> = text.lines().collect();
        lines.sort_unstable();
        if lines == expected {
            return;
        }
        assert!(lines.len() <= expected.len(), "unexpected lines: {lines:?}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the log never became complete");
}

#[test]
fn benchmark_measures_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let result = bench(&RealFs::new(dir.path()), 8192, 5).unwrap();
    assert_eq!(result.syncs.len(), 5);
    assert!(result.elapsed >= result.syncs.iter().sum::<Duration>());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn unlinked_file_check_passes_on_a_normal_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let fs = RealFs::new(dir.path());
    assert!(reads_unlinked_file(&fs).unwrap());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
