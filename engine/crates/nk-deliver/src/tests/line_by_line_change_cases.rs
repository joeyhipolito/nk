//! A change of ten lines or fewer of text can be read line by line, so that the question about delivering it can
//! show the lines themselves.

use super::*;

fn lines(path: &str, lines: &[&str]) -> FileLines {
    FileLines { path: path.to_string(), lines: lines.iter().map(|l| l.to_string()).collect() }
}

fn delivery(fx: &Fx) -> Delivery {
    plan(&fx.accepted(), fx.patch_mode("x.patch"), &fx.settings()).unwrap()
}

#[test]
fn a_small_change_is_its_added_and_removed_lines_file_by_file_with_no_context() {
    let fx = Fx::with_run();
    let found = delivery(&fx).changed_lines(10).unwrap();
    assert_eq!(found, Some(vec![lines("a.txt", &["-one", "+hello"]), lines("b.txt", &["+more"]), lines("c.txt", &["+new"])]));
}

#[test]
fn a_change_of_ten_lines_has_them_and_one_of_eleven_has_none() {
    let mut fx = Fx::new();
    let ten = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
    fx.make_run(&[&[("ten.txt", ten)]]);
    let d = delivery(&fx);
    assert_eq!(d.totals.insertions, 10);
    let found = d.changed_lines(10).unwrap().unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].lines.len(), 10);

    let mut fx = Fx::new();
    fx.make_run(&[&[("eleven.txt", "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\n")]]);
    assert_eq!(delivery(&fx).changed_lines(10).unwrap(), None, "eleven lines are more than ten: no lines");
    // Lines removed count as lines of the change as well.
    let mut fx = Fx::new();
    fx.make_run(&[&[("a.txt", "1\n2\n3\n4\n5\n6\n"), ("b.txt", "x\ny\nz\nw\nv\nu\n")]]);
    let d = delivery(&fx);
    assert_eq!(d.totals.insertions + d.totals.deletions, 6 + 1 + 6 + 1);
    assert_eq!(d.changed_lines(10).unwrap(), None, "added and removed lines are counted together");
}

#[test]
fn a_change_that_is_not_text_has_no_lines() {
    let mut fx = Fx::new();
    fx.make_run(&[&[("blob.bin", "a\0b\0c\0"), ("a.txt", "two\n")]]);
    assert_eq!(delivery(&fx).changed_lines(10).unwrap(), None, "one file that is not text: the lines of the rest are not the change");
}

#[test]
fn a_path_with_a_space_a_deleted_file_and_a_file_with_no_final_newline_are_read_as_they_are() {
    let mut fx = Fx::new();
    fx.make_run(&[&[("my notes.txt", "one\n"), ("b.txt", "<delete>"), ("c.txt", "no newline")]]);
    let found = delivery(&fx).changed_lines(10).unwrap();
    assert_eq!(found, Some(vec![lines("b.txt", &["-base"]), lines("c.txt", &["+no newline"]), lines("my notes.txt", &["+one"])]));
}
