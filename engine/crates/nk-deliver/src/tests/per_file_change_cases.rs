//! The change is read file by file as well as in total, so that the words said about it
//! can name the files.

use super::*;

fn file(path: &str, insertions: u32, deletions: u32, not_text: bool) -> FileStat {
    FileStat { path: path.to_string(), insertions, deletions, not_text }
}

#[test]
fn the_change_is_kept_file_by_file_with_each_files_lines_and_the_totals_still_add_up() {
    let fx = Fx::with_run();
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(d.files, vec![file("a.txt", 1, 1, false), file("b.txt", 1, 0, false), file("c.txt", 1, 0, false)]);
    assert_eq!(d.totals, Stat { files: 3, insertions: 3, deletions: 1 });
    assert_eq!(d.files.iter().map(|f| f.insertions).sum::<u32>(), d.totals.insertions);
    assert_eq!(d.files.iter().map(|f| f.deletions).sum::<u32>(), d.totals.deletions);
}

#[test]
fn a_file_that_is_not_text_has_no_counts_and_says_so() {
    let mut fx = Fx::new();
    fx.make_run(&[&[("blob.bin", "a\0b\0c\0")]]);
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(d.files, vec![file("blob.bin", 0, 0, true)]);
    assert_eq!(d.totals, Stat { files: 1, insertions: 0, deletions: 0 }, "the totals count it as a changed file only, as before");
}

#[test]
fn a_path_with_a_space_or_a_non_ascii_letter_is_kept_as_it_is() {
    let mut fx = Fx::new();
    fx.make_run(&[&[("my notes.txt", "one\ntwo\n"), ("café/menu.txt", "x\n")]]);
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(d.files, vec![file("café/menu.txt", 1, 0, false), file("my notes.txt", 2, 0, false)]);
}

#[test]
fn a_run_that_did_not_end_accepted_says_how_it_ended_and_an_accepted_one_says_nothing() {
    let fx = Fx::with_run();
    let accepted = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(accepted.not_accepted(), None);
    let cancelled = fx.log("cancelled", Some(RunOutcome::Cancelled));
    let insist = Settings { allow_unaccepted: true, ..fx.settings() };
    let d = plan(&cancelled, fx.patch_mode("x.patch"), &insist).unwrap();
    assert_eq!(d.not_accepted().as_deref(), Some("it was cancelled"));
    let unfinished = fx.log("unfinished", None);
    let d = plan(&unfinished, fx.patch_mode("x.patch"), &insist).unwrap();
    assert!(d.not_accepted().is_some_and(|why| why.contains("never finished")));
}

#[test]
fn a_renamed_file_is_two_files_the_old_path_removed_and_the_new_one_added() {
    let mut fx = Fx::new();
    fx.make_run(&[&[("a.txt", "<delete>"), ("renamed.txt", "one\n")]]);
    let d = plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap();
    assert_eq!(d.files, vec![file("a.txt", 0, 1, false), file("renamed.txt", 1, 0, false)]);
}
