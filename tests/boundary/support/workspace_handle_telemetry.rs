//! Parsers shared with component contracts; host probes never use guest counts.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Handles {
    pub descriptors: usize,
    pub shared: usize,
}

pub fn handles(output: &str, roots: &[&str]) -> Handles {
    let mut counts = Handles::default();
    let mut descriptor = false;
    for line in output.lines() {
        if let Some(fd) = line.strip_prefix('f') {
            descriptor = !fd.is_empty() && fd.bytes().all(|b| b.is_ascii_digit());
            counts.descriptors += usize::from(descriptor);
        } else if let Some(path) = line.strip_prefix('n') {
            if descriptor
                && roots.iter().any(|root| {
                    path == *root || path.strip_prefix(root).is_some_and(|s| s.starts_with('/'))
                })
            {
                counts.shared += 1;
                descriptor = false;
            }
        }
    }
    counts
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Opens {
    pub total: usize,
    pub shared: usize,
    pub lost: bool,
}

pub fn opens(output: &str, roots: &[&str]) -> Opens {
    let mut counts = Opens::default();
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        counts.lost |= ["dropped", "lost events", "buffer overrun", "truncated"]
            .iter()
            .any(|s| lower.contains(s));
        if line
            .split_whitespace()
            .any(|s| ["open", "openat", "open_nocancel", "openat_nocancel"].contains(&s))
        {
            counts.total += 1;
            counts.shared += usize::from(roots.iter().any(|root| {
                line.match_indices(root).any(|(start, text)| {
                    (start == 0 || line[..start].ends_with(char::is_whitespace))
                        && line[start + text.len()..]
                            .chars()
                            .next()
                            .is_none_or(|c| c == '/' || c.is_whitespace())
                })
            }));
        }
    }
    counts
}
