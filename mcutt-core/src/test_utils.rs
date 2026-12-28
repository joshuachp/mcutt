//! Helpers shared by the tests of the crates, not part of the public API.

use core::borrow::Borrow;
use core::fmt::Display;

/// Displays the bytes one per line, to be used in the snapshots.
#[derive(Debug, Clone, Copy)]
pub struct Hexdump<T>(pub T)
where
    T: Borrow<[u8]>;

impl<T> Display for Hexdump<T>
where
    T: Borrow<[u8]>,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let buf = self.0.borrow();
        writeln!(f, "Length: {} ({:#x}) bytes", buf.len(), buf.len())?;

        for (i, b) in buf.iter().map(|b| b.to_le()).enumerate() {
            let b_h = b >> 4;
            let b_l = b & 0x0f;

            let c = if b.is_ascii_graphic() { b as char } else { '.' };

            writeln!(f, "{i:04}: | {b_h:04b} {b_l:04b} | ({b:02x}) '{c}'")?;
        }

        Ok(())
    }
}

/// Runs the assertions with the snapshots stored in the `snapshots` directory of the calling crate.
///
/// The calling crate must depend on `insta`.
#[doc(hidden)]
#[macro_export]
macro_rules! insta_snapshots {
    ($asserts:block) => {
        ::insta::with_settings!({
            snapshot_path => concat!(env!("CARGO_MANIFEST_DIR"), "/snapshots")
        }, $asserts);
    };
}

pub use crate::insta_snapshots;

#[cfg(test)]
mod tests {
    #[test]
    fn use_macro() {
        insta_snapshots!({
            insta::assert_snapshot!("used the macro");
        });
    }
}
