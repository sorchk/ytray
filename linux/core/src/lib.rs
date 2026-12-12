extern crate self as ytray_core;

/// The platform this build of YTray targets.
pub const PLATFORM: &str = "linux";

pub mod autostart;
pub mod cdp;
pub mod diagnostics;
pub mod fsutil;
pub mod identity;
pub mod instances;
pub mod launcher;
pub mod manager;
pub mod mcp;
pub mod mcp_supervisor;
pub mod paths;
pub mod process;
pub mod runtime;
pub mod settings;
pub mod shell;
pub mod update;

#[cfg(test)]
mod tests {
    #[test]
    fn core_crate_is_linked() {
        assert_eq!(ytray_core::PLATFORM, "linux");
    }
}
