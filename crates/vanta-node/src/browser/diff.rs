use serde_json::{Value, json};

const MAX_CELLS: usize = 4_000_000;

pub(super) fn diff_lines(before: &str, after: &str) -> Value {
    let (before, after) = (without_refs(before), without_refs(after));
    let (mut old, mut new): (Vec<&str>, Vec<&str>) =
        (before.lines().collect(), after.lines().collect());

    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let head: Vec<&str> = old.drain(..prefix).collect();
    new.drain(..prefix);
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let tail = old.split_off(old.len() - suffix);
    new.truncate(new.len() - suffix);

    let mut out: Vec<(char, &str)> = head.into_iter().map(|line| (' ', line)).collect();
    if old.len().saturating_mul(new.len()) > MAX_CELLS {
        out.extend(old.iter().map(|line| ('-', *line)));
        out.extend(new.iter().map(|line| ('+', *line)));
    } else {
        let width = new.len() + 1;
        let mut common = vec![0u32; (old.len() + 1) * width];
        for i in (0..old.len()).rev() {
            for j in (0..new.len()).rev() {
                common[i * width + j] = if old[i] == new[j] {
                    common[(i + 1) * width + j + 1] + 1
                } else {
                    common[(i + 1) * width + j].max(common[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < old.len() || j < new.len() {
            if i < old.len() && j < new.len() && old[i] == new[j] {
                out.push((' ', old[i]));
                i += 1;
                j += 1;
            } else if j == new.len()
                || (i < old.len() && common[(i + 1) * width + j] >= common[i * width + j + 1])
            {
                out.push(('-', old[i]));
                i += 1;
            } else {
                out.push(('+', new[j]));
                j += 1;
            }
        }
    }
    out.extend(tail.into_iter().map(|line| (' ', line)));

    let count = |mark: char| out.iter().filter(|(m, _)| *m == mark).count();
    let changes: String = out
        .iter()
        .filter(|(mark, _)| *mark != ' ')
        .map(|(mark, line)| format!("{mark}{line}\n"))
        .collect();
    json!({
        "changed": !changes.is_empty(),
        "added_lines": count('+'),
        "removed_lines": count('-'),
        "unchanged_lines": count(' '),
        "unified_diff": changes,
    })
}

fn without_refs(snapshot: &str) -> String {
    let mut out = String::with_capacity(snapshot.len());
    let mut rest = snapshot;
    while let Some(at) = rest.find(" [ref=@e") {
        let (head, tail) = rest.split_at(at);
        out.push_str(head);
        match tail.split_once(']') {
            Some((_, after)) => rest = after,
            None => {
                rest = tail;
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_changed_lines_and_ignores_refs() {
        let diff = diff_lines(
            "- a [ref=@e1]\n- b [ref=@e2]\n- c\n- d",
            "- a [ref=@e4]\n- x\n- c\n- new\n- d",
        );
        assert_eq!(diff["unified_diff"], "-- b\n+- x\n+- new\n");
        assert_eq!(diff["unchanged_lines"], 3);
        assert_eq!(
            diff_lines("- a [ref=@e1]", "- a [ref=@e9]")["changed"],
            false
        );
        assert_eq!(diff_lines("", "- a")["added_lines"], 1);
    }
}
