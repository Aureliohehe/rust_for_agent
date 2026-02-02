const MAX_LCS_CELLS: usize = 250_000;
const MAX_DIFF_LINES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op<'a> {
    Keep(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

pub fn unified_diff(old: &str, new: &str, context: usize) -> String {
    if old == new {
        return String::new();
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();

    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    let mid_ops = diff_middle(old_mid, new_mid);

    let mut ops = Vec::with_capacity(prefix + mid_ops.len() + suffix);
    for line in &old_lines[..prefix] {
        ops.push(Op::Keep(line));
    }
    ops.extend(mid_ops);
    for line in &old_lines[old_lines.len() - suffix..] {
        ops.push(Op::Keep(line));
    }

    render_unified(&ops, context)
}

fn diff_middle<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<Op<'a>> {
    let n = old.len();
    let m = new.len();
    if n == 0 {
        return new.iter().map(|l| Op::Insert(l)).collect();
    }
    if m == 0 {
        return old.iter().map(|l| Op::Delete(l)).collect();
    }
    if n.saturating_mul(m) > MAX_LCS_CELLS {
        let mut ops = Vec::with_capacity(n + m);
        ops.extend(old.iter().map(|l| Op::Delete(l)));
        ops.extend(new.iter().map(|l| Op::Insert(l)));
        return ops;
    }

    let width = m + 1;
    let mut lcs = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * width + j] = if old[i] == new[j] {
                lcs[(i + 1) * width + j + 1] + 1
            } else {
                lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
            };
        }
    }

    let mut ops = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            ops.push(Op::Keep(old[i]));
            i += 1;
            j += 1;
        } else if lcs[(i + 1) * width + j] >= lcs[i * width + j + 1] {
            ops.push(Op::Delete(old[i]));
            i += 1;
        } else {
            ops.push(Op::Insert(new[j]));
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Delete(old[i]));
        i += 1;
    }
    while j < m {
        ops.push(Op::Insert(new[j]));
        j += 1;
    }
    ops
}

fn render_unified(ops: &[Op<'_>], context: usize) -> String {
    let mut out = String::new();
    let mut emitted = 0;
    let mut old_line = 1usize;
    let mut new_line = 1usize;
    let mut idx = 0;

    while idx < ops.len() {
        if matches!(ops[idx], Op::Keep(_)) {
            old_line += 1;
            new_line += 1;
            idx += 1;
            continue;
        }

        let change_start = idx;
        let mut scan = idx;
        let mut last_change = idx;
        while scan < ops.len() {
            if matches!(ops[scan], Op::Keep(_)) {
                let mut run = scan;
                while run < ops.len() && matches!(ops[run], Op::Keep(_)) {
                    run += 1;
                }
                if run - scan > context * 2 || run == ops.len() {
                    break;
                }
                scan = run;
            } else {
                last_change = scan;
                scan += 1;
            }
        }

        let hunk_start = change_start.saturating_sub(context);
        let hunk_end = (last_change + 1 + context).min(ops.len());

        let mut pre_old = 0;
        let mut pre_new = 0;
        for op in &ops[hunk_start..change_start] {
            match op {
                Op::Keep(_) => {
                    pre_old += 1;
                    pre_new += 1;
                }
                Op::Delete(_) => pre_old += 1,
                Op::Insert(_) => pre_new += 1,
            }
        }
        let start_old = old_line - pre_old;
        let start_new = new_line - pre_new;

        let mut count_old = 0;
        let mut count_new = 0;
        let mut body = String::new();
        for op in &ops[hunk_start..hunk_end] {
            match op {
                Op::Keep(line) => {
                    count_old += 1;
                    count_new += 1;
                    body.push_str(&format!(" {line}\n"));
                }
                Op::Delete(line) => {
                    count_old += 1;
                    body.push_str(&format!("-{line}\n"));
                }
                Op::Insert(line) => {
                    count_new += 1;
                    body.push_str(&format!("+{line}\n"));
                }
            }
        }

        out.push_str(&format!(
            "@@ -{start_old},{count_old} +{start_new},{count_new} @@\n{body}"
        ));
        emitted += hunk_end - hunk_start;
        if emitted > MAX_DIFF_LINES {
            out.push_str("... [diff truncated] ...\n");
            break;
        }

        for op in &ops[change_start..hunk_end] {
            match op {
                Op::Keep(_) => {
                    old_line += 1;
                    new_line += 1;
                }
                Op::Delete(_) => old_line += 1,
                Op::Insert(_) => new_line += 1,
            }
        }
        idx = hunk_end;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unified_diff_for_edit() {
        let old = "fn main() {\n    let a = 1;\n    println!(\"{a}\");\n}\n";
        let new = "fn main() {\n    let a = 2;\n    let b = 3;\n    println!(\"{a}\");\n}\n";
        let diff = unified_diff(old, new, 1);
        assert!(diff.contains("@@ -1,3 +1,4 @@"), "{diff}");
        assert!(diff.contains("-    let a = 1;"), "{diff}");
        assert!(diff.contains("+    let a = 2;"), "{diff}");
        assert!(diff.contains("+    let b = 3;"), "{diff}");
    }

    #[test]
    fn tracks_line_numbers_across_multiple_hunks() {
        let old = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n";
        let new = "l1\nCHANGED2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nCHANGED10\n";
        let diff = unified_diff(old, new, 1);
        assert!(diff.contains("@@ -1,3 +1,3 @@"), "{diff}");
        assert!(diff.contains("@@ -9,2 +9,2 @@"), "{diff}");
    }

    #[test]
    fn empty_when_identical_and_handles_new_file() {
        assert!(unified_diff("same", "same", 3).is_empty());
        let diff = unified_diff("", "hello\nworld\n", 3);
        assert!(diff.contains("+hello\n+world\n"), "{diff}");
    }
}
