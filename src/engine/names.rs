//! Name lookups that save the caller a look: the option of a group that is not an element, and the
//! labels closest to a name nothing on screen has.

use super::exec::one_named;
use crate::model::{self, Element, Role, Snapshot};

/// Most near misses a failed name lookup lists.
const CLOSEST: usize = 5;
/// Least likeness (0..1) a label needs to be listed as a near miss.
const NEAR: f64 = 0.4;
/// Characters of a label compared as a whole (long labels are matched word by word).
const WHOLE_MAX: usize = 64;

/// A role picked from a group by its label: what `select` clicks when the group is no element.
pub(super) fn is_choice(role: Role) -> bool {
    matches!(role, Role::Radio | Role::Tab | Role::Option | Role::Check)
}

/// Strip trailing truncation ellipses (`…` / `...`) models copy from clipped `observe` labels.
pub(super) fn strip_ellipsis(s: &str) -> &str {
    let mut t = s.trim();
    loop {
        if let Some(rest) = t.strip_suffix('…') {
            t = rest.trim_end();
        } else if let Some(rest) = t.strip_suffix("...") {
            t = rest.trim_end();
        } else {
            break;
        }
    }
    t
}

/// The one choice element (radio, tab, option, checkbox) labelled `option` (exactly, else by its
/// whole words); None when there is none, an error listing them when several are.
pub(super) fn choice_named(snap: &Snapshot, option: &str) -> Result<Option<u32>, String> {
    let want = option.trim().to_lowercase();
    let trimmed = strip_ellipsis(&want);
    let options: Vec<&Element> = snap.elements.iter().filter(|e| is_option_element(e, option)).collect();
    if let Some(found) = one_named(
        option,
        options
            .iter()
            .copied()
            .filter(|e| {
                let n = e.name.trim().to_lowercase();
                n == want || (!trimmed.is_empty() && n == trimmed)
            })
            .collect(),
    )? {
        return Ok(Some(found));
    }
    one_named(option, options)
}

/// `e` is a choice element whose label holds the words of `option` in a row: selecting `option`
/// means clicking it ("M" is not part of "Remember me").
pub(super) fn is_option_element(e: &Element, option: &str) -> bool {
    let (name, want) = (words(&e.name), words(option));
    is_choice(e.role) && !want.is_empty() && name.windows(want.len()).any(|w| w == want.as_slice())
}

/// The lowercase alphanumeric words of a label.
fn words(s: &str) -> Vec<Vec<char>> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.chars().collect()).collect()
}

/// The error for a name no visible element has, listing the labels closest to it (and to the
/// option of a `select`) so a typo is fixed without another observe.
pub(super) fn name_miss(snap: &Snapshot, name: &str, option: Option<&str>) -> String {
    let wants: Vec<&str> = std::iter::once(name).chain(option).collect();
    let near = closest(snap, &wants, CLOSEST);
    if near.is_empty() {
        return format!("no visible element named \"{name}\"; observe to see the current ones");
    }
    let list: Vec<String> = near.iter().map(|e| format!("[{}] {} \"{}\"", e.id, e.role.code(), model::clip(&e.name, 40))).collect();
    format!("no visible element named \"{name}\" (closest: {})", list.join(", "))
}

/// Elements whose labels look most like any of `wants`, best first, at most `max`. Ties go to the
/// label closer as a whole, then to screen order.
fn closest<'a>(snap: &'a Snapshot, wants: &[&str], max: usize) -> Vec<&'a Element> {
    let by_score = |a: &(f64, f64), b: &(f64, f64)| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1));
    let mut scored: Vec<((f64, f64), &Element)> = snap
        .elements
        .iter()
        .filter(|e| !e.name.trim().is_empty())
        .filter_map(|e| wants.iter().map(|w| likeness(w, &e.name)).max_by(by_score).map(|s| (s, e)))
        .filter(|(s, _)| s.0 >= NEAR)
        .collect();
    scored.sort_by(|a, b| by_score(&b.0, &a.0).then(a.1.id.cmp(&b.1.id)));
    scored.into_iter().take(max).map(|(_, e)| e).collect()
}

/// How alike two labels look to someone who mistyped one, as (best, whole) in 0..1: compared as
/// a whole, or word by word weighted by word length, where a word that begins the other counts
/// as nearly the same.
fn likeness(want: &str, name: &str) -> (f64, f64) {
    let (a, b) = (want.trim().to_lowercase(), name.trim().to_lowercase());
    let whole = similarity(&a.chars().take(WHOLE_MAX).collect::<Vec<_>>(), &b.chars().take(WHOLE_MAX).collect::<Vec<_>>());
    let (wa, wb) = (words(&a), words(&b));
    let total: usize = wa.iter().map(Vec::len).sum();
    if total == 0 || wb.is_empty() {
        return (whole, whole);
    }
    let by_word: f64 = wa.iter().map(|x| x.len() as f64 * wb.iter().map(|y| word_likeness(x, y)).fold(0.0, f64::max)).sum();
    (whole.max(by_word / total as f64), whole)
}

fn word_likeness(a: &[char], b: &[char]) -> f64 {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let prefix = if short.len() >= 4 && short.len() * 2 >= long.len() && long.starts_with(short) { 0.9 } else { 0.0 };
    similarity(a, b).max(prefix)
}

/// 1 minus the edit distance (with swaps of neighbours) over the longer length.
fn similarity(a: &[char], b: &[char]) -> f64 {
    let longest = a.len().max(b.len());
    if longest == 0 {
        return 0.0;
    }
    1.0 - edit_distance(a, b) as f64 / longest as f64
}

/// Optimal string alignment distance: insertions, deletions, substitutions and adjacent swaps.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let w = b.len() + 1;
    let mut d: Vec<usize> = vec![0; (a.len() + 1) * w];
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            d[i * w + j] = if i == 0 || j == 0 {
                i + j
            } else {
                let mut v = (d[(i - 1) * w + j] + 1).min(d[i * w + j - 1] + 1).min(d[(i - 1) * w + j - 1] + usize::from(a[i - 1] != b[j - 1]));
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    v = v.min(d[(i - 2) * w + j - 2] + 1);
                }
                v
            };
        }
    }
    d[a.len() * w + b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Flags, Rect};

    fn snap(els: &[(u32, Role, &str)]) -> Snapshot {
        Snapshot {
            elements: els
                .iter()
                .map(|(id, role, name)| Element { id: *id, role: *role, name: name.to_string(), value: None, flags: Flags::default(), rect: Rect::default(), locator: None })
                .collect(),
            ..Snapshot::default()
        }
    }

    fn ids(v: &[&Element]) -> Vec<u32> {
        v.iter().map(|e| e.id).collect()
    }

    #[test]
    fn closest_puts_typos_first_and_leaves_unrelated_labels_out() {
        let s = snap(&[(1, Role::Link, "Help"), (2, Role::Button, "Submit order"), (3, Role::Input, "Email"), (4, Role::Button, "Submit"), (5, Role::Button, "")]);
        assert_eq!(ids(&closest(&s, &["Sumbit"], 5)), vec![4, 2]);
        assert_eq!(ids(&closest(&s, &["Emial"], 5)), vec![3]);
        assert!(closest(&s, &["Checkout"], 5).is_empty());
    }

    #[test]
    fn closest_matches_word_by_word_and_lists_at_most_max() {
        let s = snap(&[(1, Role::Button, "Log in"), (2, Role::Link, "Sign up"), (3, Role::Button, "Add to cart"), (4, Role::Link, "Go to settings")]);
        assert_eq!(ids(&closest(&s, &["Sign in"], 5)), vec![2, 1]);
        assert_eq!(ids(&closest(&s, &["Sign in"], 1)), vec![2]);
        assert_eq!(ids(&closest(&s, &["Add to bag"], 5)), vec![3], "a shared short word alone is no match");
    }

    #[test]
    fn closest_scores_each_label_by_its_best_matching_want() {
        let s = snap(&[(1, Role::Radio, "Post"), (2, Role::Radio, "Courier"), (3, Role::Button, "Next")]);
        assert_eq!(ids(&closest(&s, &["Delivery", "Curier"], 5)), vec![2]);
    }

    #[test]
    fn a_name_miss_keeps_its_prefix_with_or_without_near_labels() {
        let s = snap(&[(7, Role::Button, "Next"), (8, Role::Input, "Email")]);
        assert_eq!(name_miss(&s, "Nxet", None), "no visible element named \"Nxet\" (closest: [7] btn \"Next\")");
        assert_eq!(name_miss(&s, "Zebra", None), "no visible element named \"Zebra\"; observe to see the current ones");
    }

    #[test]
    fn choice_named_finds_one_choice_and_refuses_to_guess_between_two() {
        let s = snap(&[(1, Role::Button, "Courier"), (2, Role::Radio, "Courier (2 days)"), (3, Role::Radio, "Post"), (4, Role::Tab, "Post")]);
        assert_eq!(choice_named(&s, "courier"), Ok(Some(2)));
        assert_eq!(choice_named(&s, "Express"), Ok(None));
        assert!(choice_named(&s, "Post").unwrap_err().contains("matches 2 elements"));
    }

    #[test]
    fn an_option_is_matched_by_whole_words_not_by_letters_inside_a_word() {
        let s = snap(&[(1, Role::Check, "Remember me"), (2, Role::Radio, "M"), (3, Role::Radio, "Courier (2 days)")]);
        assert_eq!(choice_named(&s, "M"), Ok(Some(2)));
        assert_eq!(choice_named(&snap(&[(1, Role::Check, "Remember me")]), "M"), Ok(None));
        assert_eq!(choice_named(&s, "2 days"), Ok(Some(3)));
        assert!(!is_option_element(&s.elements[0], "M"));
        assert!(is_option_element(&s.elements[2], "courier"));
    }

    #[test]
    fn only_a_choice_labelled_like_the_option_is_the_option() {
        let s = snap(&[(1, Role::Radio, "Courier (2 days)"), (2, Role::Radio, "Post"), (3, Role::Combo, "Courier")]);
        assert!(is_option_element(&s.elements[0], "courier"));
        assert!(!is_option_element(&s.elements[1], "Courier"));
        assert!(!is_option_element(&s.elements[2], "Courier"));
    }

    #[test]
    fn named_strips_trailing_ellipsis_without_breaking_real_ellipsis_labels() {
        use super::super::exec::named;
        let s = snap(&[
            (1, Role::Button, "Very long confirmation button text"),
            (2, Role::Menu, "Save As…"),
            (3, Role::Menu, "Save As PDF"),
            (4, Role::Button, "..."),
        ]);
        assert_eq!(named(&s, "Very long confirmation…"), Ok(Some(1)));
        assert_eq!(named(&s, "Very long confirmation..."), Ok(Some(1)));
        assert_eq!(named(&s, "Save As…"), Ok(Some(2)));
        assert_eq!(named(&s, "..."), Ok(Some(4)));
    }
}

#[test]
fn prefix_bonus_requires_a_meaningful_length() {
    let score = |a: &str, b: &str| word_likeness(&a.chars().collect::<Vec<_>>(), &b.chars().collect::<Vec<_>>());
    assert!(score("cat", "cataloguing") < 0.5);
    assert!(score("auto", "automatically") < 0.5);
    assert!(score("Назван", "Название") >= 0.9);
}
