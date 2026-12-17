//! Instruction-update diffs: TS `instructionUpdateDiff`
//! in `packages/core/src/bots/instruction-diff.ts`.

/// TS `instructionUpdateDiff`: a unified diff with two
/// lines of context, collapsing long unchanged runs.
pub fn instruction_update_diff(before: &str, after: &str) -> String {
    if before.trim().is_empty() {
        return after.to_owned();
    }
    let before_lines: Vec<&str> = before.split_inclusive('\n').collect();
    let after_lines: Vec<&str> = after.split_inclusive('\n').collect();
    let diff = shortest_edit(&before_lines, &after_lines);
    let Some(lines) = diff else {
        let mut out = String::new();
        for line in &before_lines {
            out.push_str(&format!("-{line}"));
            if !line.ends_with('\n') {
                out.push('\n');
            }
        }
        for line in &after_lines {
            out.push_str(&format!("+{line}"));
            if !line.ends_with('\n') {
                out.push('\n');
            }
        }
        return out;
    };
    const CONTEXT: usize = 2;
    let mut shown = vec![false; lines.len()];
    for (index, line) in lines.iter().enumerate() {
        if line.0 == ' ' {
            continue;
        }
        let from = index.saturating_sub(CONTEXT);
        let to = (index + CONTEXT).min(lines.len() - 1);
        for slot in shown.iter_mut().take(to + 1).skip(from) {
            *slot = true;
        }
    }
    let show_all = !shown.contains(&true);
    let mut out: Vec<String> = Vec::new();
    let mut hidden: Vec<String> = Vec::new();
    let flush = |hidden: &mut Vec<String>, out: &mut Vec<String>| {
        if hidden.len() > 1 {
            out.push(format!("… {} unchanged lines", hidden.len()));
        } else {
            out.append(hidden);
        }
    };
    for (index, (sign, text)) in lines.iter().enumerate() {
        let rendered = format!("{sign} {text}");
        if show_all || shown[index] {
            flush(&mut hidden, &mut out);
            out.push(rendered);
        } else {
            hidden.push(rendered);
        }
    }
    flush(&mut hidden, &mut out);
    out.join("\n")
}

fn same_line(a: &str, b: &str) -> bool {
    a == b && !a.contains(crate::secret_values::REDACTED_MARKER)
}

/// Shortest edit script (Myers), `None` past the cap.
fn shortest_edit(before: &[&str], after: &[&str]) -> Option<Vec<(char, String)>> {
    const MAX_CHANGED: usize = 500;
    let limit = (before.len() + after.len()).min(MAX_CHANGED);
    let offset = limit as i32 + 1;
    let size = 2 * limit + 3;
    let mut furthest = vec![0i32; size];
    let mut rounds: Vec<Vec<i32>> = Vec::new();
    let mut d = 0usize;
    'outer: loop {
        if d > limit {
            return None;
        }
        let mut k = -(d as i32);
        while k <= d as i32 {
            let idx = (offset + k) as usize;
            let mut x = if k == -(d as i32)
                || (k != d as i32 && furthest[idx - 1] < furthest[idx + 1])
            {
                furthest[idx + 1]
            } else {
                furthest[idx - 1] + 1
            };
            let mut y = x - k;
            while (x as usize) < before.len()
                && (y as usize) < after.len()
                && same_line(before[x as usize], after[y as usize])
            {
                x += 1;
                y += 1;
            }
            furthest[idx] = x;
            if (x as usize) >= before.len() && (y as usize) >= after.len() {
                rounds.push(furthest[(offset as usize - d)..=(offset as usize + d)].to_vec());
                break 'outer;
            }
            k += 2;
        }
        rounds.push(furthest[(offset as usize - d)..=(offset as usize + d)].to_vec());
        d += 1;
    }
    // Walk back.
    let mut reversed: Vec<(char, String)> = Vec::new();
    let mut x = before.len() as i32;
    let mut y = after.len() as i32;
    fn keep(
        before: &[&str],
        x: &mut i32,
        y: &mut i32,
        to_x: i32,
        to_y: i32,
        reversed: &mut Vec<(char, String)>,
    ) {
        while *x > to_x && *y > to_y {
            *x -= 1;
            *y -= 1;
            reversed.push((' ', before[*x as usize].to_owned()));
        }
    }
    for dd in (1..rounds.len()).rev() {
        let previous = |k: i32| -> i32 {
            rounds[dd - 1][(k + dd as i32 - 1) as usize]
        };
        let k = x - y;
        let added = k == -(dd as i32)
            || (k != dd as i32 && previous(k - 1) < previous(k + 1));
        let from_k = if added { k + 1 } else { k - 1 };
        let from_x = previous(from_k);
        let from_y = from_x - from_k;
        if added {
            keep(before, &mut x, &mut y, from_x, from_y + 1, &mut reversed);
            y -= 1;
            reversed.push(('+', after[y as usize].to_owned()));
        } else {
            keep(before, &mut x, &mut y, from_x + 1, from_y, &mut reversed);
            x -= 1;
            reversed.push(('-', before[x as usize].to_owned()));
        }
    }
    keep(before, &mut x, &mut y, 0, 0, &mut reversed);
    reversed.reverse();
    Some(reversed)
}
