//! Opening text files to import.
use crate::error::AppError;
use std::fs::File;
use std::io::{BufRead, BufReader};

/// Opens a UTF-8 text file past its byte order mark; UTF-16 is refused rather than misread.
pub(crate) fn open_text(path: &str) -> Result<BufReader<File>, AppError> {
    let mut r = BufReader::new(File::open(path).map_err(AppError::io)?);
    let head = r.fill_buf().map_err(AppError::io)?;
    if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
        return Err(AppError::Parse("the file is UTF-16 text; save it as UTF-8 first".into()));
    }
    if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
        r.consume(3);
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn a_byte_order_mark_is_skipped_and_utf16_refused() {
        let path = std::env::temp_dir().join(format!("lumiong_test_bom_{}.txt", std::process::id()));
        let p = path.to_string_lossy().to_string();
        let read = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            open_text(&p).map(|mut r| {
                let mut s = String::new();
                r.read_to_string(&mut s).unwrap();
                s
            })
        };
        assert_eq!(read(b"\xEF\xBB\xBFabc").unwrap(), "abc");
        assert_eq!(read(b"abc").unwrap(), "abc");
        assert_eq!(read(b"").unwrap(), "");
        assert!(read(b"\xFF\xFEa\0").is_err());
        let _ = std::fs::remove_file(&path);
    }
}
