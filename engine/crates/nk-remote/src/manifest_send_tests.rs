//! The machine is sent only what it lacks, compressed and in parts; a secret-named file can be allowed by its exact path; a failure on
//! the machine with files left out is confirmed here. A child of `remote_check_tests`, so it uses the same world: the stand-in tool, a
//! repository, a workspace and a checker. "The machine" is a folder, so a test can look at what is really there (and change it, as a command
//! that ran there would). No test calls the real `colab` tool.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::{AtOnce, real, repo_key};

/// The machine's copy of the workspace (one check at a time: `<root>/<key>/ws`).
fn machine_ws(w: &World) -> PathBuf {
    w.root.join("machine-root").join(repo_key(&real(&w.repo))).join("ws")
}

/// What each upload the stand-in copied carried, oldest first: where it went and how many bytes.
fn uploads(w: &World) -> Vec<(String, u64)> {
    let text = std::fs::read_to_string(w.world.join("uploads.log")).unwrap_or_default();
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|v| Some((v["remote"].as_str()?.to_string(), v["bytes"].as_u64()?)))
        .collect()
}

/// The bytes that went up after the first `before` uploads.
fn wire_since(w: &World, before: usize) -> u64 {
    uploads(w)[before..].iter().map(|(_, bytes)| bytes).sum()
}

/// How many `upload` calls the stand-in heard whose arguments hold `needle` (a part tried again is heard again).
fn attempts(w: &World, needle: &str) -> usize {
    let text = std::fs::read_to_string(w.world.join("calls.log")).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["sub"] == "upload" && v["args"].to_string().contains(needle)).count()
}

/// The note of what was sent.
fn sent_note(result: &CheckResult) -> String {
    result.notes.iter().find(|(_, text)| text.starts_with("sent ")).map(|(_, text)| text.clone()).unwrap_or_else(|| format!("(no note of what was sent) {}", notes_text(result)))
}

/// Bytes that do not compress, the same for the same seed.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// `files` files of about `each` bytes in `dir`, each different from the others and easy to compress.
fn big_tree(dir: &Path, files: usize, each: usize) {
    std::fs::create_dir_all(dir.join("big")).unwrap();
    for n in 0..files {
        let block: Vec<u8> = (0..4096usize).map(|at| ((at * 7 + n * 13) % 251) as u8).collect();
        let mut bytes = Vec::with_capacity(each);
        while bytes.len() < each {
            bytes.extend_from_slice(&block);
        }
        std::fs::write(dir.join("big").join(format!("file-{n:04}.bin")), bytes).unwrap();
    }
}

fn run_before(w: &World, command: &str) -> CheckResult {
    w.checker.run_before_work(&w.check(command, 60), &w.ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap()
}

/// (a) A second check on a tree of 200 MB that did not change uploads under 1 MB: the manifest, and nothing else.
#[test]
fn a_second_check_on_an_unchanged_200_mb_tree_uploads_under_1_mb() {
    let w = World::plain();
    big_tree(&w.ws, 200, 1_000_000);
    let first = w.run("echo one #remote");
    assert!(first.passed && first.place.is_some(), "{first:?} {}", notes_text(&first));
    assert!(sent_note(&first).contains("the copy there was empty: the whole workspace was sent"), "{}", sent_note(&first));
    assert!(sent_note(&first).starts_with("sent 201 of 201 file(s), 200."), "{}", sent_note(&first));
    let on_machine = std::fs::read_dir(machine_ws(&w).join("big")).unwrap().count();
    assert_eq!(on_machine, 200, "the whole tree is there");
    let before = uploads(&w).len();
    let second = w.run("echo two #remote");
    assert!(second.passed && second.place.is_some(), "{second:?} {}", notes_text(&second));
    let wire = wire_since(&w, before);
    assert!(wire < 1_000_000, "the second check put {wire} bytes on the wire");
    assert!(sent_note(&second).starts_with("sent 0 of 201 file(s) (the machine had them all) in "), "{}", sent_note(&second));
    assert_eq!(uploads(&w).len() - before, 1, "only the manifest went up: {:?}", &uploads(&w)[before..]);
}

/// (b) One changed file arrives with its new bytes, and its time on the machine is later than before; a file that did not change keeps its
/// time there. (c) A file removed from the workspace is removed on the machine.
#[test]
fn a_changed_file_arrives_with_a_later_time_and_a_removed_file_is_removed() {
    let w = World::plain();
    std::fs::write(w.ws.join("a.txt"), "one").unwrap();
    std::fs::write(w.ws.join("b.txt"), "stay").unwrap();
    std::fs::create_dir_all(w.ws.join("sub")).unwrap();
    std::fs::write(w.ws.join("sub/c.txt"), "doomed").unwrap();
    assert!(w.run("cat a.txt #remote").place.is_some());
    let time = |name: &str| std::fs::metadata(machine_ws(&w).join(name)).unwrap().modified().unwrap();
    let (a_before, b_before) = (time("a.txt"), time("b.txt"));
    assert_eq!(std::fs::read_to_string(machine_ws(&w).join("sub/c.txt")).unwrap(), "doomed");

    std::thread::sleep(Duration::from_millis(30));
    std::fs::write(w.ws.join("a.txt"), "two, longer").unwrap();
    std::fs::remove_file(w.ws.join("sub/c.txt")).unwrap();
    let second = w.run("cat a.txt #remote");
    assert!(second.passed && second.place.is_some() && second.output_tail.contains("two, longer"), "{second:?} {}", notes_text(&second));
    assert!(sent_note(&second).starts_with("sent 1 of 3 file(s), 11 B in "), "one file of three: {}", sent_note(&second));
    assert_eq!(std::fs::read_to_string(machine_ws(&w).join("a.txt")).unwrap(), "two, longer");
    assert!(time("a.txt") > a_before, "its time there is the time it arrived");
    assert_eq!(time("b.txt"), b_before, "a file that did not change keeps the time it arrived with");
    assert!(!machine_ws(&w).join("sub/c.txt").exists(), "a file removed from the workspace is removed there");
}

/// (d) A check that rewrites a sent file on the machine: the next check gets the workspace's bytes back, though nothing changed here.
#[test]
fn a_file_a_check_rewrote_on_the_machine_gets_the_workspaces_bytes_back_on_the_next_check() {
    let w = World::plain();
    std::fs::write(w.ws.join("a.txt"), "one").unwrap();
    let first = w.run("echo hacked > a.txt; cat a.txt #remote");
    assert!(first.passed && first.output_tail.contains("hacked"), "{first:?}");
    let second = w.run("cat a.txt #remote");
    assert!(second.passed && second.place.is_some() && second.output_tail.trim() == "one", "the workspace's bytes, not the ones the check left: {second:?}");
    assert!(sent_note(&second).starts_with("sent 1 of 2 file(s), 3 B in "), "{}", sent_note(&second));
}

/// (e) A slot that was wiped, and a machine that was recreated under the same name, get everything sent, and the check runs on the right bytes.
#[test]
fn a_wiped_slot_and_a_recreated_machine_get_everything_sent() {
    let w = World::plain();
    std::fs::write(w.ws.join("a.txt"), "one").unwrap();
    assert!(w.run("cat a.txt #remote").place.is_some());
    std::fs::remove_dir_all(machine_ws(&w)).unwrap();
    let wiped = w.run("cat a.txt #remote");
    assert!(wiped.passed && wiped.place.is_some() && wiped.output_tail.trim() == "one", "{wiped:?} {}", notes_text(&wiped));
    assert!(sent_note(&wiped).starts_with("sent 2 of 2 file(s)") && sent_note(&wiped).contains("the copy there was empty"), "{}", sent_note(&wiped));
    // The machine is recreated under the same name: everything on it is gone, and nk's own records are stale until it finds out.
    assert_eq!(w.checker.remote().stop_now(Duration::from_secs(5)).unwrap(), StopOutcome::Stopped);
    // (The stand-in keeps the machine's folder outside the machine itself: a new machine has none of it.)
    std::fs::remove_dir_all(w.root.join("machine-root")).unwrap();
    let again = w.run("cat a.txt #remote");
    assert!(again.passed && again.place.is_some() && again.output_tail.trim() == "one", "{again:?} {}", notes_text(&again));
    assert!(sent_note(&again).starts_with("sent 2 of 2 file(s)") && sent_note(&again).contains("the copy there was empty"), "{}", sent_note(&again));
}

/// (f) A cancel between the upload and the placement leaves a slot that the next check repairs: its bytes are the workspace's, and what the
/// cancelled visit uploaded is removed by the next one.
#[test]
fn a_cancel_between_the_upload_and_the_placement_leaves_a_slot_the_next_check_repairs() {
    let w = World::plain();
    std::fs::write(w.ws.join("a.txt"), "one").unwrap();
    assert!(w.run("cat a.txt #remote").place.is_some());
    std::fs::write(w.ws.join("a.txt"), "two, changed").unwrap();
    // The upload of the changed file is copied and then held for 5 s: the cancel comes in that moment.
    std::fs::write(w.world.join("hold-after-upload"), ".incoming. 5").unwrap();
    let before = uploads(&w).len();
    let cancel = CancelToken::new();
    let fault = std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            for _ in 0..4000 {
                if uploads(&w)[before..].iter().any(|(remote, _)| remote.contains(".incoming.tar.gz.part-")) {
                    cancel.cancel();
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let result = w.try_run("cat a.txt #remote", 60, &cancel);
        watcher.join().unwrap();
        result.err()
    });
    assert_eq!(fault.map(|f| f.kind), Some(FaultKind::Cancelled), "the check was cancelled");
    assert_eq!(std::fs::read_to_string(machine_ws(&w).join("a.txt")).unwrap(), "one", "nothing was placed");
    let parts = |w: &World| std::fs::read_dir(w.root.join("machine-root")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(".incoming.tar.gz.part-")).count();
    assert_eq!(parts(&w), 1, "what the cancelled visit uploaded is still there");
    let next = w.run("cat a.txt #remote");
    assert!(next.passed && next.place.is_some() && next.output_tail.contains("two, changed"), "{next:?} {}", notes_text(&next));
    assert_eq!(std::fs::read_to_string(machine_ws(&w).join("a.txt")).unwrap(), "two, changed");
    assert_eq!(parts(&w), 0, "and the next visit removed it");
}

/// (g) A part that fails once is sent again alone; a part that fails 3 times makes the check run here.
#[test]
fn a_part_that_fails_once_is_sent_again_alone_and_one_that_fails_three_times_makes_the_check_run_here() {
    let w = World::new("", r#", "part_mb": 1"#);
    std::fs::write(w.ws.join("noise.bin"), noise(7, 3_500_000)).unwrap();
    std::fs::write(w.world.join("fail-upload-for"), ".incoming.tar.gz.part-0001 1").unwrap();
    let there = w.run("wc -c < noise.bin | tr -d ' ' #remote");
    assert!(there.passed && there.place.is_some() && there.output_tail.trim() == "3500000", "{there:?} {}", notes_text(&there));
    assert_eq!((attempts(&w, ".incoming.tar.gz.part-0000"), attempts(&w, ".incoming.tar.gz.part-0001"), attempts(&w, ".incoming.tar.gz.part-0002")), (1, 2, 1), "only the part that failed was sent again");
    assert!(attempts(&w, ".incoming.tar.gz.part-0003") == 1, "the gzipped tar of 3.5 MB of noise is four parts of 1 MiB");

    let bad = World::new("", r#", "part_mb": 1"#);
    std::fs::write(bad.ws.join("noise.bin"), noise(8, 3_500_000)).unwrap();
    std::fs::write(bad.world.join("fail-upload-for"), ".incoming.tar.gz.part-0001 3").unwrap();
    let here = bad.run(&format!("{}; wc -c < noise.bin | tr -d ' ' #remote", bad.there_marker()));
    assert!(here.passed && here.place.is_none() && here.output_tail.trim() == "3500000", "ran here: {here:?}");
    assert!(notes_text(&here).contains("failed 3 times"), "{}", notes_text(&here));
    assert_eq!((attempts(&bad, ".incoming.tar.gz.part-0001"), attempts(&bad, ".incoming.tar.gz.part-0002")), (3, 0), "three tries, and the next part was never reached");
    assert_eq!(bad.ran_there(), 0);
}

/// (h) Two checks in two slots send at once: their parts interleave (each part is a call of its own, and the other slot gets a turn between
/// parts), and neither waits past `call_wait`.
#[test]
fn two_slots_sending_at_once_take_turns_between_parts_and_neither_waits_past_call_wait() {
    let w = World::new("", r#", "checks_at_once": 2, "part_mb": 1"#);
    let make = |name: &str, seed: u64| {
        let ws = w.root.join(name);
        std::fs::create_dir_all(&ws).unwrap();
        git(&ws, &["init", "-q"]);
        std::fs::write(ws.join("tracked.txt"), "tracked\n").unwrap();
        std::fs::write(ws.join("noise.bin"), noise(seed, 5_200_000)).unwrap();
        git(&ws, &["add", "tracked.txt"]);
        git(&ws, &["commit", "-q", "-m", "one"]);
        w.repos.note(&ws, &w.repo);
        ws
    };
    let (one, two) = (make("one", 1), make("two", 2));
    std::fs::write(w.world.join("slow-upload-each"), "0.12").unwrap();
    let remote = w.checker.remote().clone().with_limits(Limits { lock_wait: Duration::from_secs(60), result_poll: Duration::from_secs(1), ..quick() }).with_at_once(AtOnce { call_wait: Duration::from_secs(4), ..AtOnce::default() });
    let checker = RemoteChecker::new(ProcessChecker::new(), remote, w.repos.clone());
    let run = |ws: &Path| checker.run_with(&w.check("wc -c < noise.bin | tr -d ' ' #remote", 150), ws, &CancelToken::new(), &[], &|_, _, _| Ok(())).unwrap();
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| run(&one));
        let b = scope.spawn(|| run(&two));
        (a.join().unwrap(), b.join().unwrap())
    });
    for r in [&a, &b] {
        assert!(r.passed && r.place.is_some() && r.output_tail.trim() == "5200000", "neither fell back to this Mac: {r:?} {}", notes_text(r));
        assert!(!notes_text(r).contains("was in use by another call"), "{}", notes_text(r));
    }
    let order: Vec<char> = uploads(&w)
        .iter()
        .filter(|(remote, _)| remote.contains(".incoming.tar.gz.part-"))
        .filter_map(|(remote, _)| if remote.contains("-s1.") { Some('1') } else if remote.contains("-s2.") { Some('2') } else { None })
        .collect();
    let turns = order.windows(2).filter(|pair| pair[0] != pair[1]).count();
    assert!(order.len() >= 10 && turns >= 3, "the parts of the two slots interleave: {order:?}");
}

/// (i) A link and a file whose bytes equal the link's target are told apart, in both directions.
#[test]
fn a_link_and_a_file_whose_bytes_equal_its_target_are_told_apart() {
    let w = World::plain();
    std::fs::write(w.ws.join("target.txt"), "hello").unwrap();
    std::os::unix::fs::symlink("target.txt", w.ws.join("link")).unwrap();
    std::fs::write(w.ws.join("plain"), "target.txt").unwrap();
    let command = "test -L link && test ! -L plain && cat link plain #remote";
    let first = w.run(command);
    assert!(first.passed && first.place.is_some(), "{first:?} {}", notes_text(&first));
    // On the machine the link is a file with the link's target as its bytes, and the file is a link to that target.
    let (link, plain) = (machine_ws(&w).join("link"), machine_ws(&w).join("plain"));
    std::fs::remove_file(&link).unwrap();
    std::fs::write(&link, "target.txt").unwrap();
    std::fs::remove_file(&plain).unwrap();
    std::os::unix::fs::symlink("target.txt", &plain).unwrap();
    let second = w.run(command);
    assert!(second.passed && second.place.is_some(), "the kind is told apart: {second:?} {}", notes_text(&second));
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink() && std::fs::symlink_metadata(&plain).unwrap().is_file(), "both put right again");
    assert!(sent_note(&second).starts_with("sent 2 of 4 file(s)"), "{}", sent_note(&second));
}

/// A repository with a tracked `credentials.ts` (what `tsc` needs), a tracked `webhook-secrets.server.ts` and an untracked `.env.local`
/// beside them; the workspace is the same.
fn world_with_credentials(rule: &str) -> World {
    World::with_setup(rule, "", &|repo, ws| {
        for dir in [repo, ws] {
            std::fs::create_dir_all(dir.join("src/server/admin")).unwrap();
            std::fs::write(dir.join("src/server/admin/credentials.ts"), "export const credentials = 1\n").unwrap();
            std::fs::write(dir.join("src/server/admin/webhook-secrets.server.ts"), "export const hooks = 2\n").unwrap();
            std::fs::write(dir.join("src/server/admin/.env.local"), "K=V\n").unwrap();
            if dir == repo {
                git(repo, &["init", "-q"]);
            }
            git(dir, &["add", "src/server/admin/credentials.ts", "src/server/admin/webhook-secrets.server.ts"]);
        }
        git(repo, &["commit", "-q", "-m", "one"]);
    })
}

/// (j) `send_also` sends a tracked file whose name looks like a secret's, by its exact path; `.env.local` beside it stays out; a path that
/// git does not track in the repository is refused when the settings are read.
#[test]
fn send_also_sends_a_tracked_credentials_file_and_not_the_env_file_beside_it_and_an_untracked_path_is_refused() {
    let w = world_with_credentials(r#", "send_also": ["src/server/admin/credentials.ts"]"#);
    let there = w.run("ls -a src/server/admin #remote");
    assert!(there.passed && there.place.is_some(), "{there:?} {}", notes_text(&there));
    assert!(there.output_tail.contains("credentials.ts") && !there.output_tail.contains(".env.local") && !there.output_tail.contains("webhook-secrets"), "{}", there.output_tail);
    let note = sent_note(&there);
    assert!(note.contains("1 file(s) named like secrets sent because `send_also` names them"), "{note}");
    assert!(note.contains("left out 2 file(s) named like secrets"), "the env file and the webhook file that is not named stay out: {note}");
    assert!(machine_ws(&w).join("src/server/admin/credentials.ts").exists() && !machine_ws(&w).join("src/server/admin/.env.local").exists());

    let repo = w.repo.display();
    let parse = |paths: &str| {
        let text = format!(r#"{{"program": "/bin/colab", "repositories": [{{"repo": "{repo}", "send_when": ["x"], "send_also": {paths}}}]}}"#);
        // A path that is not tracked refuses that repository's rule: the file is still read.
        match RemoteSettings::parse(&text, Path::new("/x/remote.json")) {
            Ok(settings) => settings.repositories[0].refused.clone(),
            Err(fault) => Some(fault.message),
        }
    };
    assert_eq!(parse(r#"["src/server/admin/credentials.ts"]"#), None, "a tracked path is accepted");
    let untracked = parse(r#"["src/server/admin/.env.local"]"#).unwrap();
    assert!(untracked.contains("`send_also`") && untracked.contains("secret's by its shape") && untracked.contains(".env.local"), "{untracked}");
    assert!(parse(r#"["src/server/admin/missing.ts"]"#).unwrap().contains("does not track"));
    for bad in [r#"["src/**/*.ts"]"#, r#"["/etc/passwd"]"#, r#"["../x"]"#, r#"["src/./a.ts"]"#, r#"[".git/config"]"#, r#"["src/server/"]"#] {
        assert!(parse(bad).unwrap_or_default().contains("exact relative paths"), "{bad}: {:?}", parse(bad));
    }
}

/// (k) A check run before the work that fails on the machine while a file was left out as a secret is run here, and the result here counts;
/// with no file left out the same fail is the result, as it was.
#[test]
fn a_failure_on_the_machine_with_a_secret_left_out_is_confirmed_here_before_the_work_too() {
    let w = World::plain();
    std::fs::write(w.ws.join("client-secrets.json"), "{}").unwrap();
    // On the machine the file is not there, so the command fails by a plain exit; here it is, so the command passes.
    let command = "ls | grep -q client-secrets #remote";
    let before = run_before(&w, command);
    assert!(before.passed && before.place.is_none(), "run here, and the result here counts: {before:?} {}", notes_text(&before));
    let said = notes_text(&before);
    assert!(said.contains("1 file(s) named like secrets") && said.contains("were left out of what was sent") && said.contains("before the work") && said.contains("but passed here"), "{said}");
    assert_eq!(w.counts().failed_there_passed_here, 1);
    assert_eq!(w.counts().failed_there_before_work, 0, "it was not taken as a result of the machine");
    // After the work, with `confirm_fail_here` false, the machine's fail would have been the result; with a file left out it is not.
    let off = World::new(r#", "confirm_fail_here": false"#, "");
    std::fs::write(off.ws.join("client-secrets.json"), "{}").unwrap();
    let after = off.run(command);
    assert!(after.passed && after.place.is_none(), "{after:?} {}", notes_text(&after));
    // And with nothing left out, a plain fail before the work is the machine's result, as it always was.
    let plain = World::plain();
    let plain_before = run_before(&plain, "exit 3 #remote");
    assert!(!plain_before.passed && plain_before.place.is_some() && plain_before.exit_code == Some(3), "{plain_before:?}");
}

/// `part_mb` is a whole number from 1 to 48 (16 when not said).
#[test]
fn part_mb_is_a_whole_number_from_1_to_48_and_16_when_not_said() {
    let parse = |top: &str| RemoteSettings::parse(&format!(r#"{{"program": "/bin/colab"{top}}}"#), Path::new("/x/remote.json"));
    assert_eq!(parse("").unwrap().part_mb, 16);
    assert_eq!(parse(r#", "part_mb": 1"#).unwrap().part_mb, 1);
    assert_eq!(parse(r#", "part_mb": 48"#).unwrap().part_mb, 48);
    for bad in ["0", "49", "16.5", "\"16\"", "-1"] {
        let said = parse(&format!(r#", "part_mb": {bad}"#)).err().map(|f| f.message).unwrap_or_default();
        assert!(said.contains("`part_mb`"), "{bad}: {said}");
    }
}

/// The runner, run directly: a `run` job that carries a manifest the copy does not match (nothing was sent that the manifest names) is a
/// fault and its command never runs; an `ask` says what is lacking by what is on the disk, and says `all` when an older runner's list is there.
#[test]
fn the_runner_never_starts_a_command_on_a_copy_that_is_not_the_manifest_and_an_ask_reads_the_disk() {
    let d = Direct::new();
    let manifest = |entries: serde_json::Value| -> serde_json::Value {
        let raw = serde_json::json!({"v": 1, "entries": entries}).to_string().into_bytes();
        let gz = d.path("manifest.gz");
        crate::send::gzip_bytes(&raw, &gz, &CancelToken::new()).unwrap();
        let bytes = std::fs::read(&gz).unwrap();
        let mut sha = crate::sha256::Sha256::new();
        sha.update(&bytes);
        let part = d.root.join(format!("k.{}.manifest.gz.part-0000", bytes.len()));
        std::fs::write(&part, &bytes).unwrap();
        serde_json::json!({"parts": [part.display().to_string()], "sha256": sha.finish(), "size": bytes.len()})
    };
    let a_hash = crate::sha256::sha256_hex(b"A");
    let entries = serde_json::json!([{"p": "a.txt", "k": "f", "m": 420, "s": 1, "h": a_hash}]);
    let ws = d.root.join("k/ws");
    std::fs::create_dir_all(&ws).unwrap();

    // An ask on an empty copy: everything is lacking.
    let ask = |id: &str, entries: &serde_json::Value| {
        let job = serde_json::json!({"kind": "ask", "id": id, "nonce": "n", "root": d.root, "key": "k", "env": {}, "wait": 3, "manifest": manifest(entries.clone())});
        d.run(&["start"], &job.to_string())
    };
    let said = ask("ask1", &entries);
    assert!(said.contains("NK-RESULT") && said.contains("\"all\": true") && said.contains("\"have\": 0"), "{said}");
    // The file is there with the right bytes and mode: nothing is lacking. With other bytes: it is.
    std::fs::write(ws.join("a.txt"), "A").unwrap();
    std::fs::set_permissions(ws.join("a.txt"), std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    let said = ask("ask2", &entries);
    assert!(said.contains("\"missing\": []") && said.contains("\"have\": 1"), "{said}");
    std::fs::write(ws.join("a.txt"), "B").unwrap();
    let said = ask("ask3", &entries);
    assert!(said.contains("\"all\": true"), "the only entry differs, so none is had: {said}");
    // An older runner's list is there: nothing can be believed, everything is lacking.
    std::fs::write(ws.join("a.txt"), "A").unwrap();
    std::fs::write(d.root.join("k/manifest.json"), "[\"a.txt\"]").unwrap();
    let said = ask("ask4", &entries);
    assert!(said.contains("\"all\": true"), "{said}");
    std::fs::remove_file(d.root.join("k/manifest.json")).unwrap();

    // A run whose manifest names a file that is not there and that sent nothing: a fault, and the command never ran.
    let marker = d.path("ran");
    let more = serde_json::json!({"manifest": manifest(serde_json::json!([{"p": "gone.txt", "k": "f", "m": 420, "s": 1, "h": a_hash}]))});
    let said = d.run(&["start"], &d.job("run1", &format!("touch {}", marker.display()), more));
    assert!(said.contains("is not what was sent") && said.contains("\"fault\""), "{said}");
    assert!(!marker.exists(), "the command did not run on a copy that is not the workspace");
}
