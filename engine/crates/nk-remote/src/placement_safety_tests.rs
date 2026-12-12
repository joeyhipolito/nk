//! A link on the way to a file never lets a placement write or remove outside the copy (W1); one repository whose
//! `send_also` is refused does not refuse the file (W2); `send_also` never lifts a name that is a secret by its shape (W3); what is sent
//! cannot unpack past what the manifest allows and a job names only its own parts (N6); the parts of a send are removed on every end (N8).
//! A child of `remote_check_tests` (same world, same stand-in tool, same `Direct` runner). No test calls the real `colab` tool.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::{real, repo_key};

/// The machine's copy of the workspace (one check at a time: `<root>/<key>/ws`).
fn machine_ws(w: &World) -> PathBuf {
    w.root.join("machine-root").join(repo_key(&real(&w.repo))).join("ws")
}

/// The spec of an upload of `bytes` (one part named like the parts nk makes: `<key>.<what>.part-0000` in the root).
fn one_part(d: &Direct, what: &str, bytes: &[u8]) -> serde_json::Value {
    let mut sha = crate::sha256::Sha256::new();
    sha.update(bytes);
    let part = d.root.join(format!("k.{what}.part-0000"));
    std::fs::write(&part, bytes).unwrap();
    serde_json::json!({"parts": [part.display().to_string()], "sha256": sha.finish(), "size": bytes.len()})
}

/// The manifest of `entries` as the spec of its upload.
fn manifest_spec(d: &Direct, what: &str, entries: serde_json::Value) -> serde_json::Value {
    let raw = serde_json::json!({"v": 1, "entries": entries}).to_string().into_bytes();
    let gz = d.path(&format!("{what}.gz"));
    crate::send::gzip_bytes(&raw, &gz, &CancelToken::new()).unwrap();
    one_part(d, &format!("{what}.manifest.gz"), &std::fs::read(&gz).unwrap())
}

/// A gzipped tar, made by python, with members named `names` (each holding `A`), as the spec of its upload.
fn tar_spec(d: &Direct, what: &str, names: &[&str]) -> serde_json::Value {
    let script = "import sys,io,tarfile,gzip\nbuf=io.BytesIO()\nt=tarfile.open(fileobj=buf,mode='w')\nfor n in sys.argv[2:]:\n    i=tarfile.TarInfo(n); i.size=1; i.mode=0o644; t.addfile(i,io.BytesIO(b'A'))\nt.close()\ngzip.open(sys.argv[1],'wb').write(buf.getvalue())\n";
    let out = d.path(&format!("{what}.tar.gz"));
    let status = Command::new(crate::testing::python()).arg("-I").arg("-c").arg(script).arg(&out).args(names).status().unwrap();
    assert!(status.success());
    one_part(d, &format!("{what}.incoming.tar.gz"), &std::fs::read(&out).unwrap())
}

fn entry(name: &str) -> serde_json::Value {
    serde_json::json!({"p": name, "k": "f", "m": 420, "s": 1, "h": crate::sha256::sha256_hex(b"A")})
}

/// W1: a command left `ws/out -> <a folder outside the copy>` on the machine, and the workspace has `out/x`. The next check is sent
/// `out/x`; the placement makes `out` a real folder again and writes `out/x` there, and the file the link led to is not touched, not
/// removed and not written. Without the fix the placement looks through the link: it removes the outside `x` and writes the new one there.
#[test]
fn a_link_left_on_the_machine_where_a_folder_was_is_replaced_and_nothing_outside_the_copy_is_touched() {
    let w = World::plain();
    std::fs::create_dir_all(w.ws.join("out")).unwrap();
    std::fs::write(w.ws.join("out/x"), "inside").unwrap();
    assert!(w.run("cat out/x #remote").place.is_some());
    // What a command on the machine could have left: `out` is a link to somewhere else, where an `x` of someone else's lives.
    let outside = w.root.join("outside-the-copy");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("x"), "OUTSIDE").unwrap();
    std::fs::write(outside.join("keep"), "KEEP").unwrap();
    std::fs::remove_dir_all(machine_ws(&w).join("out")).unwrap();
    std::os::unix::fs::symlink(&outside, machine_ws(&w).join("out")).unwrap();

    let again = w.run("cat out/x #remote");
    assert!(again.passed && again.place.is_some() && again.output_tail.contains("inside"), "{again:?} {}", notes_text(&again));
    assert_eq!(std::fs::read_to_string(outside.join("x")).unwrap(), "OUTSIDE", "the file the link led to was not touched");
    assert_eq!(std::fs::read_to_string(outside.join("keep")).unwrap(), "KEEP");
    let kind = std::fs::symlink_metadata(machine_ws(&w).join("out")).unwrap();
    assert!(kind.is_dir() && !kind.file_type().is_symlink(), "`out` is a real folder of the copy again");
    assert_eq!(std::fs::read_to_string(machine_ws(&w).join("out/x")).unwrap(), "inside");
    // And the check after that is not a fault: the copy is whole, so nothing is sent.
    let third = w.run("cat out/x #remote");
    assert!(third.passed && third.place.is_some(), "{third:?} {}", notes_text(&third));
}

/// W1: a name in the manifest that leaves the copy (`..`, absolute) is refused before anything is touched: nothing is placed, the list
/// of placed names is not even written, and nothing is made outside the copy.
#[test]
fn a_name_that_leaves_the_copy_is_refused_before_anything_is_touched() {
    let d = Direct::new();
    for (n, name) in ["../evil.txt", "/tmp/nk-placement-evil.txt", "a/../../evil.txt"].iter().enumerate() {
        let id = format!("run{n}");
        let more = serde_json::json!({"manifest": manifest_spec(&d, &format!("m{n}"), serde_json::json!([entry(name)])), "incoming": tar_spec(&d, &format!("t{n}"), &[name])});
        let said = d.run(&["start"], &d.job(&id, "true", more));
        assert!(said.contains("\"fault\"") && said.contains("leaves the workspace"), "{name}: {said}");
        assert!(said.contains("the manifest names a file that leaves the workspace"), "refused up front, before any placement: {said}");
        assert!(!d.root.join("k/placed.json").exists(), "{name}: nothing was recorded as placed");
        assert!(!d.root.join("k/evil.txt").exists() && !Path::new("/tmp/nk-placement-evil.txt").exists());
    }
}

/// N6: what is sent unpacks to at most what the manifest and the tar's own blocks account for; a gzip that unpacks to far more is a fault,
/// the plain file is not left behind.
#[test]
fn what_was_sent_that_unpacks_to_more_than_the_manifest_allows_is_refused() {
    let d = Direct::new();
    let script = "import sys,gzip\ngzip.open(sys.argv[1],'wb').write(b'\\0'*40_000_000)\n";
    let bomb = d.path("bomb.gz");
    assert!(Command::new(crate::testing::python()).arg("-I").arg("-c").arg(script).arg(&bomb).status().unwrap().success());
    let bytes = std::fs::read(&bomb).unwrap();
    assert!(bytes.len() < 200_000, "the bomb is small on the wire: {} bytes", bytes.len());
    let more = serde_json::json!({"manifest": manifest_spec(&d, "m", serde_json::json!([entry("a.txt")])), "incoming": one_part(&d, "incoming.tar.gz", &bytes)});
    let said = d.run(&["start"], &d.job("run1", "true", more));
    assert!(said.contains("\"fault\"") && said.contains("unpacks to more than the manifest allows"), "{said}");
    let leftovers: Vec<_> = std::fs::read_dir(d.root.join("k")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("incoming-")).collect();
    assert!(leftovers.is_empty(), "no plain file of the unpacked bytes is left: {leftovers:?}");
}

/// N6: a job names the parts to read and to remove; one that is not this copy's own (outside the root, or not named for the slot) is
/// refused and the file is neither read nor removed.
#[test]
fn a_job_never_makes_the_runner_read_or_remove_a_file_that_is_not_one_of_its_own_parts() {
    let d = Direct::new();
    let victim = d.path("victim.txt");
    std::fs::write(&victim, "precious").unwrap();
    let other = d.root.join("other-slot.1.incoming.tar.gz.part-0000");
    std::fs::write(&other, "someone else's").unwrap();
    for (n, path) in [victim.clone(), other.clone()].iter().enumerate() {
        let manifest = manifest_spec(&d, &format!("m{n}"), serde_json::json!([entry("a.txt")]));
        // The manifest's own part is honest; the incoming spec names the victim.
        let incoming = serde_json::json!({"parts": [path.display().to_string()], "sha256": "0", "size": 8});
        let said = d.run(&["start"], &d.job(&format!("run{n}"), "true", serde_json::json!({"manifest": manifest, "incoming": incoming})));
        assert!(said.contains("\"fault\"") && said.contains("not one of this copy's own parts"), "{path:?}: {said}");
        assert!(victim.exists() && other.exists(), "neither file was removed");
    }
    // A manifest whose part is the victim: refused too, and the file stays.
    let own_name = serde_json::json!({"parts": [victim.display().to_string()], "sha256": "0", "size": 8});
    let said = d.run(&["start"], &d.job("run9", "true", serde_json::json!({"manifest": own_name, "incoming": null})));
    assert!(said.contains("\"fault\"") && said.contains("not one of this copy's own parts"), "{said}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
}

/// N8: a visit that faults leaves none of its uploaded parts on the machine: the manifest's parts and the tar's parts are removed on the
/// fault, and an `ask` whose manifest cannot be read removes the manifest's parts too.
#[test]
fn the_parts_of_a_send_are_removed_on_every_end_a_fault_included() {
    let d = Direct::new();
    let manifest = manifest_spec(&d, "m", serde_json::json!([entry("gone.txt")]));
    let incoming = tar_spec(&d, "t", &["other.txt"]);
    let parts = |spec: &serde_json::Value| -> Vec<PathBuf> { spec["parts"].as_array().unwrap().iter().map(|p| PathBuf::from(p.as_str().unwrap())).collect() };
    let (m_parts, t_parts) = (parts(&manifest), parts(&incoming));
    assert!(m_parts.iter().chain(&t_parts).all(|p| p.exists()));
    let said = d.run(&["start"], &d.job("run1", "true", serde_json::json!({"manifest": manifest, "incoming": incoming})));
    assert!(said.contains("\"fault\""), "the tar names a file the manifest does not: {said}");
    assert!(m_parts.iter().chain(&t_parts).all(|p| !p.exists()), "every part of the send is gone after the fault");

    // An ask whose manifest is not a gzip: a fault, and the parts it was sent are gone.
    let bad = one_part(&d, "bad.manifest.gz", b"not a gzip at all");
    let bad_parts = parts(&bad);
    let ask = serde_json::json!({"kind": "ask", "id": "ask1", "nonce": "n", "root": d.root, "key": "k", "env": {}, "wait": 3, "manifest": bad});
    let said = d.run(&["start"], &ask.to_string());
    assert!(said.contains("\"fault\"") && said.contains("the manifest cannot be read"), "{said}");
    assert!(bad_parts.iter().all(|p| !p.exists()), "the manifest's parts went with the fault");
}

/// Two repositories, each a real git repository with a tracked `src/credentials.ts`; the first one's `send_also` also names a file that
/// is not tracked.
fn two_repos() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let make = |name: &str| {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/credentials.ts"), "export const c = 1\n").unwrap();
        std::fs::write(dir.join("src/.env.production"), "K=V\n").unwrap();
        std::fs::write(dir.join("deploy.pem"), "key\n").unwrap();
        std::fs::write(dir.join("untracked.ts"), "x\n").unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["add", "src/credentials.ts", "src/.env.production", "deploy.pem"]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        dir
    };
    let a = make("a");
    let b = make("b");
    (tmp, a, b)
}

fn settings_of(a: &Path, a_also: &str, b: &Path, b_also: &str) -> RemoteSettings {
    let text = format!(
        r##"{{"program": "/bin/colab", "repositories": [
            {{"repo": "{}", "send_when": ["#remote"], "send_also": {a_also}}},
            {{"repo": "{}", "send_when": ["#remote"], "send_also": {b_also}}}]}}"##,
        a.display(),
        b.display()
    );
    RemoteSettings::parse(&text, Path::new("/x/remote.json")).unwrap()
}

/// W2: one repository whose `send_also` names a path git does not track has its own rule refused (its checks run here, the reason is kept
/// to be shown) and `remote.json` is still read: the other repository still goes to the machine.
#[test]
fn one_repository_with_a_send_also_git_does_not_track_is_refused_alone_and_the_other_still_goes_remote() {
    let (_tmp, a, b) = two_repos();
    let settings = settings_of(&a, r#"["untracked.ts"]"#, &b, r#"["src/credentials.ts"]"#);
    let (rule_a, rule_b) = (&settings.repositories[0], &settings.repositories[1]);
    let why = rule_a.refused.clone().unwrap();
    assert!(why.contains("`send_also` names `untracked.ts`") && why.contains("does not track") && why.contains("checks run here"), "{why}");
    assert!(!rule_a.chooses("echo hi #remote"), "the refused rule sends nothing");
    assert!(rule_a.send_also.is_empty());
    assert_eq!(rule_b.refused, None);
    assert!(rule_b.chooses("echo hi #remote"), "the other repository still goes remote");
    assert_eq!(rule_b.send_also, vec!["src/credentials.ts".to_string()]);
}

/// W3: `send_also` lifts only names that hold the word `secret` or `credential`; a name that is a secret by its shape (`.env.production`,
/// `deploy.pem`) refuses the repository's rule with the path named, even though git tracks it, and `plan` does not send it either.
#[test]
fn send_also_never_lifts_a_name_that_is_a_secret_by_its_shape() {
    let (_tmp, a, b) = two_repos();
    for bad in ["src/.env.production", "deploy.pem"] {
        let settings = settings_of(&a, &format!(r#"["{bad}"]"#), &b, r#"["src/credentials.ts"]"#);
        let why = settings.repositories[0].refused.clone().unwrap_or_default();
        assert!(why.contains(bad) && why.contains("secret's by its shape") && why.contains("`secret` or `credential`"), "{bad}: {why}");
        assert!(!settings.repositories[0].chooses("x #remote"));
        assert_eq!(settings.repositories[1].refused, None);
    }
    let fine = settings_of(&a, r#"["src/credentials.ts"]"#, &b, "[]");
    assert_eq!(fine.repositories[0].refused, None, "a name holding only the word credentials is lifted");

    // Defense in depth: even handed the shape-secret path as `also`, the plan leaves it out and counts it.
    let plan = crate::send::plan(&a, Path::new("git"), &["src/.env.production".to_string(), "src/credentials.ts".to_string()], &CancelToken::new()).unwrap();
    let sent: Vec<String> = plan.items.iter().map(|i| String::from_utf8_lossy(&i.rel).into_owned()).collect();
    assert!(sent.contains(&"src/credentials.ts".to_string()) && !sent.contains(&"src/.env.production".to_string()) && !sent.contains(&"deploy.pem".to_string()), "{sent:?}");
}
