//! Reading the complete lines appended to a JSONL file since a byte offset.

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

use anyhow::Result;

/// Calls `f(offset, line)` for every complete line from `from` on, and returns
/// the offset just past the last one. A last line without a newline is still
/// being written, so it is left for the next call.
pub fn for_each(path: &Path, from: u64, mut f: impl FnMut(u64, &str) -> Result<()>) -> Result<u64> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut buf = Vec::new();
    let mut offset = from;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 || buf.last() != Some(&b'\n') {
            return Ok(offset);
        }
        if let Ok(line) = std::str::from_utf8(&buf[..n - 1]) {
            f(offset, line)?;
        }
        offset += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_an_unfinished_line_for_later() {
        let path = std::env::temp_dir().join(format!("agent-tui-lines-{}.jsonl", std::process::id()));
        std::fs::write(&path, "a\nbc\nunfinished").unwrap();
        let mut seen = Vec::new();
        let end = for_each(&path, 0, |o, l| {
            seen.push((o, l.to_string()));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, vec![(0, "a".into()), (2, "bc".into())]);
        assert_eq!(end, 5);
        std::fs::remove_file(path).unwrap();
    }
}
