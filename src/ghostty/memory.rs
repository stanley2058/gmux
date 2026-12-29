//! Scrollback compression and memory accounting.

use std::mem;

use super::{ffi, Error, GhosttyResultExt, Terminal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionProgress {
    /// This platform can't return compressed pages to the system.
    Unsupported,
    Pending,
    Complete,
}

/// Totals across the primary and alternate screens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    pub virtual_bytes: u64,
    pub resident_bytes: u64,
    pub compressed_pages: u64,
    pub compressed_bytes: u64,
    pub image_bytes: u64,
}

impl Terminal {
    /// Opaque token that changes whenever there may be new work for
    /// `compress_step`. Only equality is meaningful.
    pub fn compression_activity(&self) -> Result<u64, Error> {
        let mut out = 0u64;
        // SAFETY: self.raw is live and out is a valid u64.
        unsafe {
            ffi::ghostty_terminal_compression_activity(self.raw, &mut out).into_result()?;
        }
        Ok(out)
    }

    /// Do one bounded slice of scrollback compression.
    pub fn compress_step(&mut self) -> Result<CompressionProgress, Error> {
        let mut out =
            ffi::GhosttyTerminalCompressionResult_GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE;
        // SAFETY: self.raw is live, borrowed mutably, and out matches the result type.
        unsafe {
            ffi::ghostty_terminal_compress(
                self.raw,
                ffi::GhosttyTerminalCompressionMode_GHOSTTY_TERMINAL_COMPRESSION_MODE_INCREMENTAL,
                &mut out,
            )
            .into_result()?;
        }
        Ok(match out {
            ffi::GhosttyTerminalCompressionResult_GHOSTTY_TERMINAL_COMPRESSION_RESULT_PENDING => {
                CompressionProgress::Pending
            }
            ffi::GhosttyTerminalCompressionResult_GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE => {
                CompressionProgress::Complete
            }
            _ => CompressionProgress::Unsupported,
        })
    }

    /// Walks every page, so it is too slow to call per write.
    pub fn memory_usage(&self) -> Result<MemoryUsage, Error> {
        let mut out = ffi::GhosttyTerminalMemoryUsage {
            size: mem::size_of::<ffi::GhosttyTerminalMemoryUsage>(),
            ..Default::default()
        };
        // SAFETY: out is a sized struct of the type MEMORY_USAGE fills in.
        unsafe {
            ffi::ghostty_terminal_get(
                self.raw,
                ffi::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_MEMORY_USAGE,
                (&mut out as *mut ffi::GhosttyTerminalMemoryUsage).cast(),
            )
            .into_result()?;
        }
        Ok(MemoryUsage {
            virtual_bytes: out.primary_virtual_bytes + out.alternate_virtual_bytes,
            resident_bytes: out.primary_resident_bytes + out.alternate_resident_bytes,
            compressed_pages: out.primary_compressed_pages + out.alternate_compressed_pages,
            compressed_bytes: out.primary_compressed_bytes + out.alternate_compressed_bytes,
            image_bytes: out.primary_image_bytes + out.alternate_image_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled_terminal() -> Terminal {
        let mut terminal = Terminal::new(80, 24, 4_000_000).unwrap();
        for line in 0..8_000 {
            terminal.write(format!("line {line} {}\r\n", "text ".repeat(12)).as_bytes());
        }
        terminal
    }

    fn compress_fully(terminal: &mut Terminal) -> CompressionProgress {
        for _ in 0..10_000 {
            match terminal.compress_step().unwrap() {
                CompressionProgress::Pending => {}
                done => return done,
            }
        }
        panic!("compression never completed");
    }

    #[test]
    fn compression_shrinks_scrollback_without_changing_it() {
        let mut terminal = filled_terminal();
        let rows = terminal.total_rows().unwrap() as u32;
        let before = terminal.memory_usage().unwrap();
        let text = terminal
            .read_text_screen((0, 0), (79, rows - 1), false)
            .unwrap();

        if compress_fully(&mut terminal) == CompressionProgress::Unsupported {
            return;
        }
        let after = terminal.memory_usage().unwrap();
        assert!(after.compressed_pages > 0);
        assert!(
            after.resident_bytes + after.compressed_bytes < before.resident_bytes / 2,
            "{before:?} -> {after:?}"
        );

        assert_eq!(
            terminal
                .read_text_screen((0, 0), (79, rows - 1), false)
                .unwrap(),
            text
        );
    }

    #[test]
    fn activity_changes_after_new_scrollback() {
        let mut terminal = filled_terminal();
        compress_fully(&mut terminal);
        let idle = terminal.compression_activity().unwrap();
        assert_eq!(terminal.compression_activity().unwrap(), idle);
        for _ in 0..2_000 {
            terminal.write(b"more output\r\n");
        }
        assert_ne!(terminal.compression_activity().unwrap(), idle);
    }
}
