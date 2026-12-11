extern crate self as ytray_core;

/// The platform this build of YTray targets.
pub const PLATFORM: &str = "linux";

pub mod diagnostics;
pub mod fsutil;
pub mod identity;
pub mod instances;
pub mod paths;
pub mod runtime;
pub mod settings;

#[cfg(test)]
mod tests {
    #[test]
    fn core_crate_is_linked() {
        assert_eq!(ytray_core::PLATFORM, "linux");
    }
}
