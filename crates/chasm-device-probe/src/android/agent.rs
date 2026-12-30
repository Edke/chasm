//! Prebuilt on-device Android JVMTI probe agents (with embedded `probe.dex`).

/// `arm64-v8a` JVMTI probe agent with embedded `probe.dex` (16 KB page aligned).
pub const AGENT_ARM64: &[u8] = include_bytes!("agent/prebuilt/libchasm_probe_arm64-v8a.so");

/// `x86_64` JVMTI probe agent with embedded `probe.dex` (16 KB page aligned).
pub const AGENT_X86_64: &[u8] = include_bytes!("agent/prebuilt/libchasm_probe_x86_64.so");

/// Filename used when staging the agent in an app's `code_cache/` directory.
pub const AGENT_FILENAME: &str = "libchasm_probe.so";

/// Returns the prebuilt JVMTI `.so` bytes for an Android ABI (`ro.product.cpu.abi`).
pub fn agent_for_abi(abi: &str) -> Option<&'static [u8]> {
    match abi.trim() {
        "arm64-v8a" => Some(AGENT_ARM64),
        "x86_64" => Some(AGENT_X86_64),
        _ => None,
    }
}
