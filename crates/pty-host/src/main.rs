//! Standalone process that owns a PTY and accepts connections via Unix socket.
//! Rust replacement for server/pty-host.ts — drop-in compatible with the same
//! Unix socket protocol, session metadata format, and WS_MSG types.
//!
//! Usage: relay-pty-host <id> <cols> <rows> <cwd> <command> [args...]

use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use tokio::time;

mod agent_state;
use agent_state::{classify, strip_ansi, AgentState, Observation};
mod term_modes;
use term_modes::{alt_screen_transition, AltScreenEvent, EscScanner, TermModes};

// ── WS_MSG constants (must match shared/types.ts) ────────────────────

const WS_MSG_DATA: u8 = 0x00;
const WS_MSG_RESIZE: u8 = 0x01;
const WS_MSG_EXIT: u8 = 0x02;
const WS_MSG_BUFFER_REPLAY: u8 = 0x03;
const WS_MSG_TITLE: u8 = 0x04;
const WS_MSG_NOTIFICATION: u8 = 0x05;
const WS_MSG_RESUME: u8 = 0x10;
const WS_MSG_SYNC: u8 = 0x11;
const WS_MSG_SESSION_STATE: u8 = 0x12;
const WS_MSG_BUFFER_REPLAY_GZ: u8 = 0x13;
const WS_MSG_SESSION_METRICS: u8 = 0x14;
const WS_MSG_CLIPBOARD: u8 = 0x16;
const WS_MSG_IMAGE: u8 = 0x17;
const WS_MSG_SPARKLINE_REQUEST: u8 = 0x18;
const WS_MSG_SPARKLINE_HISTORY: u8 = 0x19;
const WS_MSG_DETACH: u8 = 0x22;
const WS_MSG_CLEAR_SCROLLBACK: u8 = 0x23;
const WS_MSG_SET_TITLE: u8 = 0x24;
const WS_MSG_SIGNAL: u8 = 0x25;
const WS_MSG_OBSERVE: u8 = 0x26;
const WS_MSG_SET_META: u8 = 0x27;

// ── Constants ────────────────────────────────────────────────────────

const BUFFER_SIZE: usize = 10 * 1024 * 1024; // 10MB ring buffer
const ALT_BUFFER_CAP: usize = 2 * 1024 * 1024; // 2MB alt screen cap
const GZIP_THRESHOLD: usize = 4096;
const IDLE_TIMEOUT_MS: u64 = 60_000;
const JSON_WRITE_INTERVAL_MS: u64 = 5_000;
const METRICS_INTERVAL_MS: u64 = 1_000;
const RESUME_TIMEOUT_MS: u64 = 100;
const AGENT_TAIL_BYTES: usize = 4096;

// ── Ring buffer (OutputBuffer equivalent) ────────────────────────────

struct OutputBuffer {
    // Main ring buffer (normal screen content)
    buffer: Vec<u8>,
    write_pos: usize,
    filled: bool,
    max_size: usize,
    // Alt screen capture
    alt_buf: Vec<u8>,
    in_alt_screen: bool,
    alt_content_start: f64, // total_written at start of current alt content
    // Monotonic byte counter across both buffers
    total_written: f64,
    // Escape sequence scanner (shared with mode tracking)
    scanner: EscScanner,
    pending_seq: Vec<u8>, // bytes held during mid-sequence scanning
    // Terminal modes the app has set, restored on full replay
    modes: TermModes,
}

impl OutputBuffer {
    fn new(max_size: usize) -> Self {
        Self {
            buffer: vec![0u8; max_size],
            write_pos: 0,
            filled: false,
            max_size,
            alt_buf: Vec::new(),
            in_alt_screen: false,
            alt_content_start: 0.0,
            total_written: 0.0,
            scanner: EscScanner::new(),
            pending_seq: Vec::with_capacity(32),
            modes: TermModes::new(),
        }
    }

    /// Clear all buffered content. Resets ring buffer and alt screen state.
    /// Does NOT reset total_written — clients depend on monotonic offset for delta replay.
    fn clear(&mut self) {
        self.buffer.fill(0);
        self.write_pos = 0;
        self.filled = false;
        self.alt_buf.clear();
        self.in_alt_screen = false;
        self.alt_content_start = self.total_written;
        self.scanner.reset();
        self.pending_seq.clear();
    }

    /// Write data to the appropriate buffer, scanning for alt screen transitions.
    fn write(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        // Fast path: no ESC in data and scanner not mid-sequence
        if !self.scanner.is_mid_sequence() && !data.contains(&0x1b) {
            self.total_written += data.len() as f64;
            if self.in_alt_screen {
                self.write_alt_slice(data);
            } else {
                self.write_main_slice(data);
            }
            return;
        }

        // Slow path: scan byte-by-byte for alt screen transitions
        let mut chunk_start = 0;

        for i in 0..data.len() {
            let byte = data[i];

            // If we're starting a potential sequence, buffer it
            if self.scanner.is_mid_sequence() || byte == 0x1b {
                // Flush any pending plain bytes first
                if chunk_start < i {
                    let chunk = &data[chunk_start..i];
                    self.total_written += chunk.len() as f64;
                    if self.in_alt_screen {
                        self.write_alt_slice(chunk);
                    } else {
                        self.write_main_slice(chunk);
                    }
                }

                self.pending_seq.push(byte);

                if let Some(event) = self.scanner.feed(byte) {
                    self.modes.apply(&event);
                    match alt_screen_transition(&event) {
                        Some(AltScreenEvent::Enter) => {
                            // Write the enter sequence to main buffer
                            let seq = std::mem::take(&mut self.pending_seq);
                            self.total_written += seq.len() as f64;
                            self.write_main_slice(&seq);
                            self.in_alt_screen = true;
                            self.alt_buf.clear();
                            self.alt_content_start = self.total_written;
                        }
                        Some(AltScreenEvent::Exit) => {
                            // Discard alt content, write exit sequence to main
                            self.alt_buf.clear();
                            let seq = std::mem::take(&mut self.pending_seq);
                            self.total_written += seq.len() as f64;
                            self.in_alt_screen = false;
                            self.write_main_slice(&seq);
                            self.alt_content_start = self.total_written;
                        }
                        None => {
                            // Any other completed sequence stays with the current screen
                            let seq = std::mem::take(&mut self.pending_seq);
                            self.total_written += seq.len() as f64;
                            if self.in_alt_screen {
                                self.write_alt_slice(&seq);
                            } else {
                                self.write_main_slice(&seq);
                            }
                        }
                    }
                    chunk_start = i + 1;
                } else if !self.scanner.is_mid_sequence() {
                    // Sequence aborted — flush pending bytes as ordinary output
                    let seq = std::mem::take(&mut self.pending_seq);
                    self.total_written += seq.len() as f64;
                    if self.in_alt_screen {
                        self.write_alt_slice(&seq);
                    } else {
                        self.write_main_slice(&seq);
                    }
                    chunk_start = i + 1;
                } else {
                    // Still mid-sequence, keep buffering
                    chunk_start = i + 1;
                }
            }
        }

        // Flush remaining plain bytes
        if chunk_start < data.len() && !self.scanner.is_mid_sequence() {
            let chunk = &data[chunk_start..];
            self.total_written += chunk.len() as f64;
            if self.in_alt_screen {
                self.write_alt_slice(chunk);
            } else {
                self.write_main_slice(chunk);
            }
        }
        // If scanner is mid-sequence, bytes are in pending_seq and will be
        // flushed when the sequence completes or aborts on next write().
    }

    /// Write a slice to the main ring buffer.
    fn write_main_slice(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        if data.len() >= self.max_size {
            let start = data.len() - self.max_size;
            self.buffer[..self.max_size].copy_from_slice(&data[start..]);
            self.write_pos = 0;
            self.filled = true;
            return;
        }

        let space_left = self.max_size - self.write_pos;
        if data.len() <= space_left {
            self.buffer[self.write_pos..self.write_pos + data.len()].copy_from_slice(data);
            self.write_pos += data.len();
        } else {
            self.buffer[self.write_pos..self.write_pos + space_left]
                .copy_from_slice(&data[..space_left]);
            let remaining = data.len() - space_left;
            self.buffer[..remaining].copy_from_slice(&data[space_left..]);
            self.write_pos = remaining;
            self.filled = true;
        }

        if self.write_pos >= self.max_size {
            self.write_pos = 0;
            self.filled = true;
        }
    }

    /// Write a slice to the alt screen buffer, enforcing the 2MB cap.
    fn write_alt_slice(&mut self, data: &[u8]) {
        self.alt_buf.extend_from_slice(data);

        // Enforce cap: truncate from front if exceeded
        if self.alt_buf.len() > ALT_BUFFER_CAP {
            let excess = self.alt_buf.len() - ALT_BUFFER_CAP;
            self.alt_buf.drain(..excess);
            self.alt_content_start += excess as f64;
        }
    }

    /// Find the last ED mode 2 (`ESC [ 2 J`) in a slice.
    /// Returns the byte offset of the ESC, or None if not found.
    /// Only matches mode 2 (erase display), not mode 3 (erase scrollback),
    /// because clearTerminal() sends `ESC[2J ESC[3J ESC[H` and we want
    /// to truncate at the `2J` to keep the full sequence intact.
    fn find_last_screen_clear(data: &[u8]) -> Option<usize> {
        if data.len() < 4 {
            return None;
        }
        // Scan backwards for \x1b [ 2 J
        for i in (0..=data.len() - 4).rev() {
            if data[i] == 0x1b
                && data[i + 1] == b'['
                && data[i + 2] == b'2'
                && data[i + 3] == b'J'
            {
                return Some(i);
            }
        }
        None
    }

    /// Called on resize — discards old alt screen content that will be redrawn.
    fn notify_resize(&mut self) {
        if self.in_alt_screen {
            self.alt_buf.clear();
            self.alt_content_start = self.total_written;
        }
    }

    /// Read the entire buffer contents (for full replay).
    /// Returns main buffer + alt buffer (if in alt screen).
    /// Truncates at the last full-screen clear (ED mode 2/3) to avoid
    /// replaying dead frames from TUI apps that redraw via clearTerminal().
    fn read(&self) -> Vec<u8> {
        let main = if !self.filled {
            self.buffer[..self.write_pos].to_vec()
        } else {
            let mut result = Vec::with_capacity(self.max_size);
            result.extend_from_slice(&self.buffer[self.write_pos..]);
            result.extend_from_slice(&self.buffer[..self.write_pos]);
            sanitize_start(result)
        };

        let combined = if self.in_alt_screen && !self.alt_buf.is_empty() {
            let mut c = Vec::with_capacity(main.len() + self.alt_buf.len());
            c.extend_from_slice(&main);
            c.extend_from_slice(&self.alt_buf);
            c
        } else {
            main
        };

        // Truncate at the last full-screen clear — everything before is dead.
        // Apps like Claude Code (ink) send clearTerminal() = ESC[2J ESC[3J ESC[H
        // on every render cycle, so only the last frame matters for replay.
        if let Some(pos) = Self::find_last_screen_clear(&combined) {
            combined[pos..].to_vec()
        } else {
            combined
        }
    }

    /// Prefix a full-replay body with the terminal state it needs.
    ///
    /// The body is trimmed at the last screen clear, so the sequences that set
    /// the app's modes (and often the alternate-screen switch itself) are gone.
    /// Re-enter the alternate screen when the body no longer contains the
    /// switch, then restore every non-default mode. Deltas never get this: a
    /// client resuming from an offset already processed those bytes.
    fn with_replay_preamble(&self, body: &[u8]) -> Vec<u8> {
        let modes = self.modes.preamble();
        let needs_alt = self.in_alt_screen && !contains_alt_enter(body);
        if modes.is_empty() && !needs_alt {
            return body.to_vec();
        }
        let mut out = Vec::with_capacity(body.len() + modes.len() + 8);
        if needs_alt {
            out.extend_from_slice(b"\x1b[?1049h");
        }
        out.extend_from_slice(&modes);
        out.extend_from_slice(body);
        out
    }

    /// Read bytes from a global offset to the current write position.
    /// Returns None if the offset is before the buffer start (data overwritten).
    fn read_from(&self, offset: f64) -> Option<Vec<u8>> {
        if offset >= self.total_written {
            return Some(Vec::new()); // fully caught up
        }

        if self.in_alt_screen && !self.alt_buf.is_empty() {
            // Dual-buffer mode: main content ends at alt_content_start,
            // alt content spans [alt_content_start, total_written)
            if offset >= self.alt_content_start {
                // Offset is within alt buffer
                let skip = (offset - self.alt_content_start) as usize;
                if skip < self.alt_buf.len() {
                    return Some(self.alt_buf[skip..].to_vec());
                }
                return Some(Vec::new());
            }

            // Offset is in main buffer — need main delta + all alt content
            let main_delta = self.read_from_main(offset)?;
            let mut result = Vec::with_capacity(main_delta.len() + self.alt_buf.len());
            result.extend_from_slice(&main_delta);
            result.extend_from_slice(&self.alt_buf);
            Some(result)
        } else {
            // Normal mode: only main buffer
            self.read_from_main(offset)
        }
    }

    /// Read from main ring buffer only, using offset math.
    fn read_from_main(&self, offset: f64) -> Option<Vec<u8>> {
        let main_end = if self.in_alt_screen {
            self.alt_content_start
        } else {
            self.total_written
        };

        if offset >= main_end {
            return Some(Vec::new());
        }

        let main_size = self.main_size();
        let main_start = main_end - main_size as f64;

        if offset < main_start {
            return None; // too old, data overwritten
        }

        let skip_bytes = (offset - main_start) as usize;
        let raw = self.read_main_raw();
        if skip_bytes < raw.len() {
            Some(raw[skip_bytes..].to_vec())
        } else {
            Some(Vec::new())
        }
    }

    /// Total logical size across both buffers.
    #[cfg(test)]
    fn size(&self) -> usize {
        self.main_size() + if self.in_alt_screen { self.alt_buf.len() } else { 0 }
    }

    /// Size of main ring buffer content.
    fn main_size(&self) -> usize {
        if self.filled {
            self.max_size
        } else {
            self.write_pos
        }
    }

    /// Read raw linearized main buffer without sanitization.
    fn read_main_raw(&self) -> Vec<u8> {
        if !self.filled {
            return self.buffer[..self.write_pos].to_vec();
        }
        let mut result = Vec::with_capacity(self.max_size);
        result.extend_from_slice(&self.buffer[self.write_pos..]);
        result.extend_from_slice(&self.buffer[..self.write_pos]);
        result
    }

    /// Read raw linearized buffer without sanitization (backward compat).
    #[cfg(test)]
    fn read_raw(&self) -> Vec<u8> {
        self.read_main_raw()
    }

    /// Last `n` bytes of what is on screen: the alt buffer while in alt
    /// screen, otherwise the ring's linearized tail. No sanitization; the
    /// caller strips escapes and may start mid-sequence.
    fn tail(&self, n: usize) -> Vec<u8> {
        if self.in_alt_screen {
            let start = self.alt_buf.len().saturating_sub(n);
            return self.alt_buf[start..].to_vec();
        }
        let take = n.min(self.main_size());
        if take <= self.write_pos {
            return self.buffer[self.write_pos - take..self.write_pos].to_vec();
        }
        // Wrapped: the oldest part of the tail sits at the end of the ring.
        let from_end = take - self.write_pos;
        let mut out = Vec::with_capacity(take);
        out.extend_from_slice(&self.buffer[self.max_size - from_end..]);
        out.extend_from_slice(&self.buffer[..self.write_pos]);
        out
    }
}

/// When a circular buffer wraps, skip to the first newline to avoid
/// partial escape sequences / multi-byte UTF-8 characters.
/// True when `data` contains a complete alternate-screen enter sequence.
fn contains_alt_enter(data: &[u8]) -> bool {
    let mut scanner = EscScanner::new();
    data.iter()
        .filter_map(|&b| scanner.feed(b))
        .any(|e| alt_screen_transition(&e) == Some(AltScreenEvent::Enter))
}

fn sanitize_start(buf: Vec<u8>) -> Vec<u8> {
    if let Some(idx) = buf.iter().position(|&b| b == b'\n') {
        if idx == 0 {
            buf
        } else {
            buf[idx + 1..].to_vec()
        }
    } else {
        buf
    }
}

// ── Strip terminal query sequences ──────────────────────────────────

fn strip_terminal_queries(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len());
    let mut i = 0;

    while i < data.len() {
        if data[i] == 0x1b && i + 1 < data.len() && data[i + 1] == 0x5b {
            // Potential CSI sequence
            let mut j = i + 2;
            // Skip parameter and intermediate bytes (0x20-0x3f)
            while j < data.len() && data[j] >= 0x20 && data[j] <= 0x3f {
                j += 1;
            }

            if j < data.len() {
                let final_byte = data[j];
                let params = &data[i + 2..j];
                let params_str = std::str::from_utf8(params).unwrap_or("");

                // Check if this is a query we should strip
                let is_dsr = final_byte == 0x6e
                    && (params_str == "6" || params_str == "?6");
                let is_da = final_byte == 0x63
                    && (params_str.is_empty()
                        || params_str == ">"
                        || params_str == "="
                        || params_str == "0");

                if is_dsr || is_da {
                    i = j + 1;
                    continue;
                }
            }
        }

        result.push(data[i]);
        i += 1;
    }

    result
}

// ── OSC parsing ─────────────────────────────────────────────────────

/// Parse OSC 0/2 title from data. Returns (title, was_found).
fn parse_osc_title(data: &[u8]) -> Option<String> {
    // Look for ESC ] 0|2 ; <title> BEL|ESC\
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0x1b && data[i + 1] == 0x5d {
            // ESC ]
            if data[i + 2] == b'0' || data[i + 2] == b'2' {
                if i + 3 < data.len() && data[i + 3] == b';' {
                    // Find the terminator: BEL (0x07) or ESC\ (0x1b 0x5c)
                    let start = i + 4;
                    let mut end = start;
                    while end < data.len() {
                        if data[end] == 0x07 {
                            let title = String::from_utf8_lossy(&data[start..end]).to_string();
                            return Some(title);
                        }
                        if data[end] == 0x1b && end + 1 < data.len() && data[end + 1] == 0x5c {
                            let title = String::from_utf8_lossy(&data[start..end]).to_string();
                            return Some(title);
                        }
                        end += 1;
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Parse OSC 7 CWD notification from data. Returns the decoded path if found.
/// Format: ESC ] 7 ; file://hostname/path BEL|ESC\
/// The path is percent-decoded (e.g., %20 → space).
fn parse_osc7_cwd(data: &[u8]) -> Option<String> {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0x1b && data[i + 1] == 0x5d && data[i + 2] == b'7' {
            // ESC ] 7
            if i + 3 < data.len() && data[i + 3] == b';' {
                // Find the terminator: BEL (0x07) or ESC\ (0x1b 0x5c)
                let start = i + 4;
                let mut end = start;
                while end < data.len() {
                    if data[end] == 0x07 {
                        let url = String::from_utf8_lossy(&data[start..end]);
                        return extract_path_from_file_url(&url);
                    }
                    if data[end] == 0x1b && end + 1 < data.len() && data[end + 1] == 0x5c {
                        let url = String::from_utf8_lossy(&data[start..end]);
                        return extract_path_from_file_url(&url);
                    }
                    end += 1;
                }
            }
        }
        i += 1;
    }
    None
}

/// Extract and percent-decode the path from a file:// URL.
/// Handles `file:///path` (no host) and `file://hostname/path`.
fn extract_path_from_file_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    // After "file://", the next component is either empty (file:///path)
    // or a hostname (file://host/path). Either way, the path starts at the first '/'.
    let path_start = rest.find('/')?;
    let encoded_path = &rest[path_start..];
    Some(percent_decode(encoded_path))
}

/// Percent-decode a string (e.g., %20 → space, %C3%A9 → é).
fn percent_decode(input: &str) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let input_bytes = input.as_bytes();
    let mut i = 0;
    while i < input_bytes.len() {
        if input_bytes[i] == b'%' && i + 2 < input_bytes.len() {
            if let Ok(val) = u8::from_str_radix(
                &input[i + 1..i + 3],
                16,
            ) {
                bytes.push(val);
                i += 3;
                continue;
            }
        }
        bytes.push(input_bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&bytes).to_string()
}

/// Maximum clipboard payload size (1 MB)
const CLIPBOARD_MAX_SIZE: usize = 1 * 1024 * 1024;

/// Maximum decoded image size (10 MB)
const IMAGE_MAX_SIZE: usize = 10 * 1024 * 1024;

/// Simple base64 decoder (standard alphabet + padding).
fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    const DECODE_TABLE: [u8; 256] = {
        let mut t = [255u8; 256];
        let mut i = 0u8;
        while i < 26 {
            t[(b'A' + i) as usize] = i;
            t[(b'a' + i) as usize] = i + 26;
            i += 1;
        }
        let mut d = 0u8;
        while d < 10 {
            t[(b'0' + d) as usize] = d + 52;
            d += 1;
        }
        t[b'+' as usize] = 62;
        t[b'/' as usize] = 63;
        t[b'=' as usize] = 0; // padding
        t
    };

    let mut result = Vec::with_capacity(input.len() * 3 / 4);
    let filtered: Vec<u8> = input.iter().copied().filter(|&b| b != b'\n' && b != b'\r' && b != b' ').collect();
    if filtered.is_empty() {
        return Some(result);
    }

    let mut i = 0;
    while i + 3 < filtered.len() {
        let a = DECODE_TABLE[filtered[i] as usize];
        let b = DECODE_TABLE[filtered[i + 1] as usize];
        let c = DECODE_TABLE[filtered[i + 2] as usize];
        let d = DECODE_TABLE[filtered[i + 3] as usize];
        if a == 255 || b == 255 || c == 255 || d == 255 {
            return None;
        }
        result.push((a << 2) | (b >> 4));
        if filtered[i + 2] != b'=' {
            result.push((b << 4) | (c >> 2));
        }
        if filtered[i + 3] != b'=' {
            result.push((c << 6) | d);
        }
        i += 4;
    }
    Some(result)
}

/// Extract OSC 52 clipboard sequences from data. Returns (cleaned_data, clipboard_texts).
/// Format: ESC ] 52 ; <selection> ; <base64data> BEL|ESC\
/// The base64 data is decoded and returned as UTF-8 text.
fn extract_osc52_clipboard(data: &[u8]) -> (Vec<u8>, Vec<String>) {
    let mut clips = Vec::new();
    let mut cleaned = Vec::with_capacity(data.len());
    let mut i = 0;

    while i < data.len() {
        if data[i] == 0x1b && i + 1 < data.len() && data[i + 1] == 0x5d {
            // ESC ]
            // Check for "52;"
            if i + 4 < data.len() && data[i + 2] == b'5' && data[i + 3] == b'2' && data[i + 4] == b';' {
                // Find the selection parameter (single char like 'c', 'p', 's', etc.) then ';'
                let after_52 = i + 5;
                // Find the second ';' that separates selection from base64 data
                let mut semi_pos = after_52;
                while semi_pos < data.len() && data[semi_pos] != b';' {
                    // Selection parameter chars (short — usually 1-2 chars)
                    if semi_pos - after_52 > 10 {
                        break; // too long for selection param
                    }
                    semi_pos += 1;
                }
                if semi_pos < data.len() && data[semi_pos] == b';' {
                    let b64_start = semi_pos + 1;
                    // Find terminator: BEL (0x07) or ESC\ (0x1b 0x5c)
                    let mut end = b64_start;
                    let mut found = false;
                    let mut term_len = 0usize;
                    while end < data.len() {
                        if data[end] == 0x07 {
                            term_len = 1;
                            found = true;
                            break;
                        }
                        if data[end] == 0x1b && end + 1 < data.len() && data[end + 1] == 0x5c {
                            term_len = 2;
                            found = true;
                            break;
                        }
                        end += 1;
                    }
                    if found {
                        let b64_data = &data[b64_start..end];
                        // Check if this is a query (just "?")
                        if b64_data == b"?" {
                            // OSC 52 query — strip it, don't respond
                            i = end + term_len;
                            continue;
                        }
                        if let Some(decoded) = base64_decode(b64_data) {
                            if decoded.len() <= CLIPBOARD_MAX_SIZE {
                                if let Ok(text) = String::from_utf8(decoded) {
                                    clips.push(text);
                                }
                            }
                        }
                        // Strip the OSC 52 from output (don't pass to xterm)
                        i = end + term_len;
                        continue;
                    }
                }
            }
        }
        cleaned.push(data[i]);
        i += 1;
    }

    (cleaned, clips)
}

/// Extract OSC 9 notifications from data. Returns (cleaned_data, notifications).
fn extract_osc9_notifications(data: &[u8]) -> (Vec<u8>, Vec<String>) {
    let mut notifications = Vec::new();
    let mut cleaned = Vec::with_capacity(data.len());
    let mut i = 0;

    while i < data.len() {
        if data[i] == 0x1b && i + 1 < data.len() && data[i + 1] == 0x5d {
            // ESC ]
            if i + 2 < data.len() && data[i + 2] == b'9' {
                if i + 3 < data.len() && data[i + 3] == b';' {
                    // Find the terminator
                    let start = i + 4;
                    let mut end = start;
                    let mut found = false;
                    while end < data.len() {
                        if data[end] == 0x07 {
                            let msg =
                                String::from_utf8_lossy(&data[start..end]).to_string();
                            notifications.push(msg);
                            i = end + 1;
                            found = true;
                            break;
                        }
                        if data[end] == 0x1b
                            && end + 1 < data.len()
                            && data[end + 1] == 0x5c
                        {
                            let msg =
                                String::from_utf8_lossy(&data[start..end]).to_string();
                            notifications.push(msg);
                            i = end + 2;
                            found = true;
                            break;
                        }
                        end += 1;
                    }
                    if found {
                        continue;
                    }
                }
            }
        }
        cleaned.push(data[i]);
        i += 1;
    }

    (cleaned, notifications)
}

/// An extracted inline image from an iTerm2 OSC 1337 sequence.
struct InlineImage {
    /// Unique image ID (monotonic counter, formatted as string)
    id: String,
    /// MIME type inferred from magic bytes (defaults to "image/png")
    mime: String,
    /// Raw decoded image bytes
    data: Vec<u8>,
}

/// Global image counter for unique IDs within this pty-host process.
static IMAGE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Infer MIME type from the first few bytes (magic number).
fn infer_mime(data: &[u8]) -> &'static str {
    if data.len() >= 8 && data[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        "image/png"
    } else if data.len() >= 3 && data[..3] == [0xFF, 0xD8, 0xFF] {
        "image/jpeg"
    } else if data.len() >= 4 && &data[..4] == b"GIF8" {
        "image/gif"
    } else if data.len() >= 4 && &data[..4] == b"RIFF" && data.len() >= 12 && &data[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/png" // fallback
    }
}

/// Extract iTerm2 OSC 1337 inline image sequences from data.
/// Format: ESC ] 1337 ; File=[args] : base64data BEL|ESC\
/// Returns (cleaned_data, images).
/// The OSC 1337 sequences are stripped from the output (they are huge base64
/// blobs that must not go into the ring buffer). A small placeholder is
/// inserted so the cursor advances one line.
fn extract_osc1337_images(data: &[u8]) -> (Vec<u8>, Vec<InlineImage>) {
    let mut images = Vec::new();
    let mut cleaned = Vec::with_capacity(data.len());
    let mut i = 0;

    // Prefix: ESC ] 1337 ; File=
    // In bytes: 0x1b 0x5d '1' '3' '3' '7' ';' 'F' 'i' 'l' 'e' '='
    const PREFIX: &[u8] = b"\x1b]1337;File=";

    while i < data.len() {
        // Quick check: ESC at this position?
        if data[i] == 0x1b && i + PREFIX.len() <= data.len() && &data[i..i + PREFIX.len()] == PREFIX {
            let args_start = i + PREFIX.len();
            // Find the ':' that separates args from base64 data.
            // Args are key=value pairs separated by ';' (e.g., name=..;size=..;inline=1)
            let mut colon_pos = None;
            let mut j = args_start;
            while j < data.len() {
                if data[j] == b':' {
                    colon_pos = Some(j);
                    break;
                }
                // If we hit a terminator before ':', it's malformed
                if data[j] == 0x07 || (data[j] == 0x1b && j + 1 < data.len() && data[j + 1] == 0x5c) {
                    break;
                }
                j += 1;
            }

            if let Some(colon) = colon_pos {
                let b64_start = colon + 1;
                // Find terminator: BEL (0x07) or ESC\ (0x1b 0x5c)
                let mut end = b64_start;
                let mut found = false;
                let mut term_len = 0usize;
                while end < data.len() {
                    if data[end] == 0x07 {
                        term_len = 1;
                        found = true;
                        break;
                    }
                    if data[end] == 0x1b && end + 1 < data.len() && data[end + 1] == 0x5c {
                        term_len = 2;
                        found = true;
                        break;
                    }
                    end += 1;
                }

                if found {
                    let b64_data = &data[b64_start..end];

                    // Parse args to check inline=1
                    let args_str = std::str::from_utf8(&data[args_start..colon]).unwrap_or("");
                    let mut is_inline = false;
                    for arg in args_str.split(';') {
                        if let Some((key, val)) = arg.split_once('=') {
                            if key == "inline" && val == "1" {
                                is_inline = true;
                            }
                        }
                    }

                    // Only process inline images — preserve non-inline sequences
                    if !is_inline {
                        // Not inline: preserve the entire sequence in output
                        cleaned.extend_from_slice(&data[i..end + term_len]);
                        i = end + term_len;
                        continue;
                    }

                    if let Some(decoded) = base64_decode(b64_data) {
                        if !decoded.is_empty() && decoded.len() <= IMAGE_MAX_SIZE {
                            let img_id = IMAGE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let mime = infer_mime(&decoded).to_string();
                            images.push(InlineImage {
                                id: format!("img-{}", img_id),
                                mime,
                                data: decoded,
                            });

                            // Insert a placeholder line so the terminal advances the cursor.
                            // Styled with dim+italic CSI so it's unobtrusive.
                            let placeholder = format!(
                                "\x1b[2;3m[image: img-{}]\x1b[0m\r\n",
                                img_id
                            );
                            cleaned.extend_from_slice(placeholder.as_bytes());
                        }
                    }
                    // Skip past the entire OSC 1337 sequence
                    i = end + term_len;
                    continue;
                }
            }
        }
        cleaned.push(data[i]);
        i += 1;
    }

    (cleaned, images)
}

/// Results from a single OscExtractor::feed() call.
struct OscExtractResult {
    /// Cleaned data with all recognized OSC sequences stripped.
    cleaned: Vec<u8>,
    /// Extracted clipboard texts (OSC 52).
    clipboard_texts: Vec<String>,
    /// Extracted notification messages (OSC 9).
    notifications: Vec<String>,
    /// Extracted inline images (OSC 1337).
    inline_images: Vec<InlineImage>,
}

/// Stateful OSC sequence extractor that handles sequences split across
/// PTY read() boundaries. Buffers partial (unterminated) OSC sequences
/// and prepends them to the next read's data.
struct OscExtractor {
    /// Bytes from a partial OSC sequence at the end of the previous read.
    pending: Vec<u8>,
}

impl OscExtractor {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    /// Feed a chunk of PTY output. Returns cleaned data and any extracted
    /// OSC payloads. Partial OSC sequences at the end of `data` are buffered
    /// internally and will be completed on the next call.
    fn feed(&mut self, data: &[u8]) -> OscExtractResult {
        // If we have pending bytes from a previous partial sequence,
        // prepend them to form a combined buffer.
        let combined: Vec<u8>;
        let input = if self.pending.is_empty() {
            data
        } else {
            combined = [self.pending.as_slice(), data].concat();
            self.pending.clear();
            &combined
        };

        // Run the three extraction passes.
        let (after_osc9, notifications) = extract_osc9_notifications(input);
        let (after_osc52, clipboard_texts) = extract_osc52_clipboard(&after_osc9);
        let (mut cleaned, inline_images) = extract_osc1337_images(&after_osc52);

        // Check if `cleaned` ends with a partial (unterminated) OSC sequence.
        // The extract functions pass incomplete sequences through to cleaned,
        // so we need to find and stash any trailing partial for the next call.
        if let Some(partial_start) = find_trailing_partial_osc(&cleaned) {
            self.pending = cleaned.split_off(partial_start);
        }

        OscExtractResult {
            cleaned,
            clipboard_texts,
            notifications,
            inline_images,
        }
    }
}

/// Scan data for a trailing partial OSC sequence (ESC ] ... without terminator).
/// Returns the byte offset where the partial sequence starts, or None.
///
/// We look for the last ESC ] (0x1b 0x5d) and check whether it's followed
/// by a BEL (0x07) or ST (ESC \) terminator. If not, it's a partial sequence
/// that was passed through by the extract functions.
fn find_trailing_partial_osc(data: &[u8]) -> Option<usize> {
    // Search backward for the last ESC (0x1b)
    let mut i = data.len();
    while i > 0 {
        i -= 1;
        if data[i] == 0x1b {
            // Check if this could be the start of an OSC: ESC ]
            if i + 1 < data.len() && data[i + 1] == 0x5d {
                // Found ESC ]. Check if there's a terminator after it.
                // Scan forward from here looking for BEL or ESC\.
                let mut j = i + 2;
                while j < data.len() {
                    if data[j] == 0x07 {
                        // Found BEL terminator — this OSC is complete, not partial.
                        return None;
                    }
                    if data[j] == 0x1b && j + 1 < data.len() && data[j + 1] == 0x5c {
                        // Found ESC\ terminator — this OSC is complete.
                        return None;
                    }
                    j += 1;
                }
                // No terminator found — this is a partial OSC sequence.
                return Some(i);
            }
            // Lone ESC at the very end of data — do NOT buffer it.
            // It's far more likely to be the start of CSI (ESC [) than
            // OSC (ESC ]). Buffering it delays critical escape sequence
            // data, causing visible rendering stalls in programs like fzf
            // that go idle after their initial render. xterm.js's parser
            // handles split escape sequences across write() calls correctly,
            // so the ESC will be joined with the next chunk on the client.
            if i + 1 == data.len() {
                return None;
            }
        }
    }
    None
}

// ── Foreground process name resolution ──────────────────────────────

/// Resolve a PID to its process name.
/// On macOS, uses `proc_name()` from libproc.
/// On Linux, reads `/proc/<pid>/comm`.
/// Returns None if the process cannot be found (race: it may have exited).
fn get_process_name(pid: libc::pid_t) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        // libproc's proc_name: fills a buffer with the process name
        let mut buf = [0u8; 256];
        let len = unsafe {
            libc::proc_name(
                pid,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len() as u32,
            )
        };
        if len > 0 {
            return Some(
                String::from_utf8_lossy(&buf[..len as usize])
                    .trim_end_matches('\0')
                    .to_string(),
            );
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        // Linux: read /proc/<pid>/comm
        std::fs::read_to_string(format!("/proc/{}/comm", pid))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

// ── Process CWD resolution ──────────────────────────────────────────

/// Resolve a PID to its current working directory.
/// On macOS, uses `proc_pidinfo(PROC_PIDVNODEPATHINFO)` from libproc.
/// On Linux, reads `/proc/<pid>/cwd` symlink.
/// Returns None if the process cannot be found or CWD cannot be resolved.
fn get_process_cwd(pid: libc::pid_t) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        // PROC_PIDVNODEPATHINFO returns vnode path info including CWD
        const PROC_PIDVNODEPATHINFO: i32 = 9;
        // struct proc_vnodepathinfo layout (from libproc.h):
        //   pvi_cdir: struct vnode_info_path (offset 0, CWD path at +152)
        //   pvi_rdir: struct vnode_info_path (root dir)
        // Total struct size: 2352 bytes, CWD path at offset 152.
        const STRUCT_SIZE: usize = 2352;
        const CWD_PATH_OFFSET: usize = 152;
        const MAXPATHLEN: usize = 1024;

        let mut buf = vec![0u8; STRUCT_SIZE];
        let ret = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDVNODEPATHINFO,
                0,
                buf.as_mut_ptr() as *mut libc::c_void,
                STRUCT_SIZE as i32,
            )
        };
        if ret == STRUCT_SIZE as i32 {
            let path_bytes = &buf[CWD_PATH_OFFSET..CWD_PATH_OFFSET + MAXPATHLEN];
            let end = path_bytes.iter().position(|&b| b == 0).unwrap_or(MAXPATHLEN);
            if end > 0 {
                return String::from_utf8_lossy(&path_bytes[..end])
                    .to_string()
                    .into();
            }
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        // Linux: read /proc/<pid>/cwd symlink
        std::fs::read_link(format!("/proc/{}/cwd", pid))
            .ok()
            .and_then(|p| p.to_str().map(|s| s.to_string()))
    }
}

// ── Session metadata ────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct SessionMeta {
    id: String,
    command: String,
    args: Vec<String>,
    cwd: String,
    created_at: u64,
    last_activity: u64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exited_at: Option<u64>,
    cols: u16,
    rows: u16,
    pid: u32,
    started_at: String,
    total_bytes_written: f64,
    last_active_at: String,
    bytes_per_second: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    /// True after SET_TITLE; OSC title updates are ignored while pinned
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    title_pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// 1-minute bytes/sec rolling average
    bps1: f64,
    /// 5-minute bytes/sec rolling average
    bps5: f64,
    /// 15-minute bytes/sec rolling average
    bps15: f64,
    /// Name of the foreground process (None when shell itself is in foreground)
    #[serde(skip_serializing_if = "Option::is_none")]
    foreground_process: Option<String>,
    /// Heuristic agent state, recomputed every second (see agent_state.rs)
    agent_state: AgentState,
    /// Epoch millis of the last agent_state transition
    agent_state_changed_at: u64,
    /// Process-group leader pid of the foreground job (None when the shell
    /// itself is in the foreground). Same lifetime as foreground_process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    foreground_pid: Option<i32>,
    /// Epoch millis of the last keyboard input written to the pty (focus
    /// and mouse reports excluded, see `counts_as_input`). 0 = never.
    #[serde(default, skip_serializing_if = "is_zero")]
    last_input_at: u64,
    /// Parked agent record set by `relay park` through SET_META. Opaque to
    /// pty-host: stored and persisted as given (see PROTOCOL.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parked: Option<serde_json::Value>,
    /// Never auto-park this session (`relay keep`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    keep: bool,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

// ── Throughput metrics (1/5/15m) ────────────────────────────────────

struct ThroughputSample {
    instant: Instant,
    bytes: usize,
}

struct ThroughputTracker {
    samples: Vec<ThroughputSample>,
}

impl ThroughputTracker {
    fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }

    fn record(&mut self, bytes: usize) {
        self.samples.push(ThroughputSample {
            instant: Instant::now(),
            bytes,
        });
        // Prune samples older than 15 minutes
        let cutoff = Instant::now() - Duration::from_secs(15 * 60);
        self.samples.retain(|s| s.instant >= cutoff);
    }

    /// Compute average bytes/sec over the given window duration.
    fn compute_bps(&self, window: Duration) -> f64 {
        let now = Instant::now();
        let cutoff = now - window;
        let total_bytes: usize = self
            .samples
            .iter()
            .filter(|s| s.instant >= cutoff)
            .map(|s| s.bytes)
            .sum();
        let window_secs = window.as_secs_f64();
        if window_secs <= 0.0 {
            return 0.0;
        }
        total_bytes as f64 / window_secs
    }

    fn bps1(&self) -> f64 {
        self.compute_bps(Duration::from_secs(60))
    }

    fn bps5(&self) -> f64 {
        self.compute_bps(Duration::from_secs(300))
    }

    fn bps15(&self) -> f64 {
        self.compute_bps(Duration::from_secs(900))
    }
}

// ── Sparkline ring buffer (1-second bps1 history) ────────────────────

const SPARKLINE_RING_CAP: usize = 3600; // 1 hour at 1s intervals

struct SparklineRing {
    buf: Box<[f64; SPARKLINE_RING_CAP]>,
    head: usize,
    len: usize,
}

impl SparklineRing {
    fn new() -> Self {
        Self {
            buf: Box::new([0.0; SPARKLINE_RING_CAP]),
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, value: f64) {
        self.buf[self.head] = value;
        self.head = (self.head + 1) % SPARKLINE_RING_CAP;
        if self.len < SPARKLINE_RING_CAP {
            self.len += 1;
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn to_vec(&self) -> Vec<f64> {
        if self.len == 0 {
            return Vec::new();
        }
        if self.len < SPARKLINE_RING_CAP {
            self.buf[..self.len].to_vec()
        } else {
            let mut result = Vec::with_capacity(SPARKLINE_RING_CAP);
            result.extend_from_slice(&self.buf[self.head..]);
            result.extend_from_slice(&self.buf[..self.head]);
            result
        }
    }

    fn encode(&self) -> Vec<u8> {
        let values = self.to_vec();
        let mut out = Vec::with_capacity(2 + values.len() * 8);
        out.extend_from_slice(&(values.len() as u16).to_be_bytes());
        for v in &values {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out
    }
}

// ── PTY helpers (using nix/libc) ────────────────────────────────────

/// Spawn a child in a new PTY. Returns (master_fd, child_pid).
///
/// When `login` is true, argv[0] is set to `-<basename>` (e.g. `-zsh`),
/// which is the standard Unix convention used by iTerm2, tmux, and
/// Terminal.app to tell a shell to behave as a login shell. This causes
/// the shell to source login profiles (/etc/zprofile, ~/.zprofile, etc.)
/// without needing a wrapper shell like `zsh -l -c "exec zsh"`.
fn spawn_pty(
    command: &str,
    args: &[String],
    cols: u16,
    rows: u16,
    cwd: &str,
    login: bool,
) -> io::Result<(OwnedFd, libc::pid_t)> {
    let mut winsize = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    // Use forkpty
    let mut master_fd: libc::c_int = -1;
    let pid = unsafe {
        libc::forkpty(
            &mut master_fd as *mut libc::c_int,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut winsize as *mut libc::winsize,
        )
    };

    if pid < 0 {
        return Err(io::Error::last_os_error());
    }

    if pid == 0 {
        // Child process
        // Set TERM and TERM_PROGRAM so child processes (e.g. NeoVim) detect
        // the correct terminal capabilities.  We use xterm.js in the browser,
        // which doesn't support colon-separated SGR RGB (e.g. `38:2:R:G:B`).
        // Leaving TERM_PROGRAM inherited from the parent (e.g. "iTerm.app")
        // would cause NeoVim to emit colon-format colors that xterm.js v5
        // misparses, zeroing the blue channel.
        env::set_var("TERM", "xterm-256color");
        env::set_var("TERM_PROGRAM", "relay-tty");
        // Change directory
        if let Err(_) = env::set_current_dir(cwd) {
            eprintln!("pty-host: failed to chdir to {}", cwd);
        }

        // Build argv for exec
        let c_command = std::ffi::CString::new(command).unwrap_or_else(|_| {
            eprintln!("pty-host: invalid command name");
            process::exit(127);
        });

        // argv[0]: when login is true, use "-<basename>" convention (like iTerm2/tmux).
        // This tells the shell to behave as a login shell without needing a wrapper.
        let argv0 = if login {
            let basename = std::path::Path::new(command)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(command);
            std::ffi::CString::new(format!("-{}", basename)).unwrap_or_else(|_| c_command.clone())
        } else {
            c_command.clone()
        };

        let c_args: Vec<std::ffi::CString> = std::iter::once(argv0)
            .chain(args.iter().map(|a| {
                std::ffi::CString::new(a.as_str()).unwrap_or_else(|_| {
                    eprintln!("pty-host: invalid argument");
                    process::exit(127);
                })
            }))
            .collect();

        // execvp
        let c_argv: Vec<*const libc::c_char> = c_args
            .iter()
            .map(|a| a.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();

        unsafe {
            libc::execvp(c_command.as_ptr(), c_argv.as_ptr());
        }
        // If execvp returns, it failed
        let err = io::Error::last_os_error();
        eprintln!("pty-host: exec failed: {}", err);
        process::exit(127);
    }

    // Parent process
    // SAFETY: master_fd is valid from forkpty
    let owned = unsafe { OwnedFd::from_raw_fd(master_fd) };
    Ok((owned, pid))
}

/// Write client input to the PTY master on a dedicated thread.
///
/// The master fd is non-blocking (the reader relies on that), and a pty's input
/// buffer holds only about 1KB on macOS, so one write() takes what fits and
/// returns. The old writer ignored the rest, and a large paste reached the
/// program truncated to its first ~1KB. This thread writes every message in
/// full, in order, waiting in poll(2) while the pty is full. A program that
/// stops reading therefore blocks only this thread, never the tokio runtime.
fn spawn_pty_writer(fd: RawFd, mut input: mpsc::Receiver<Vec<u8>>) {
    std::thread::Builder::new()
        .name("pty-writer".into())
        .spawn(move || {
            while let Some(data) = input.blocking_recv() {
                let mut off = 0;
                while off < data.len() {
                    let rest = &data[off..];
                    let n = unsafe { libc::write(fd, rest.as_ptr() as *const libc::c_void, rest.len()) };
                    if n > 0 {
                        off += n as usize;
                        continue;
                    }
                    if n < 0 {
                        match io::Error::last_os_error().kind() {
                            io::ErrorKind::Interrupted => continue,
                            io::ErrorKind::WouldBlock => {}
                            _ => return, // EIO: the program's side of the pty is gone
                        }
                    }
                    // Full: wait until the program reads. The timeout only
                    // re-checks by retrying the write, so a missed wakeup costs
                    // at most a second, never the input.
                    let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 1000) };
                    let gone = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
                    if rc > 0 && pfd.revents & gone != 0 && pfd.revents & libc::POLLOUT == 0 {
                        return;
                    }
                }
            }
        })
        .expect("failed to spawn pty writer thread");
}

/// Resize a PTY.
///
/// Sets the winsize via `TIOCSWINSZ` on the master fd, then explicitly sends
/// `SIGWINCH` to the foreground process group on the slave side. The kernel
/// *should* deliver SIGWINCH automatically from the ioctl, but some programs
/// (notably NeoVim via libuv) don't always receive it reliably. Explicitly
/// signaling the foreground pgrp — the same belt-and-suspenders approach used
/// by tmux — ensures all well-behaved terminal applications redraw correctly.
fn resize_pty(master_fd: RawFd, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        let ret = libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws);
        if ret < 0 {
            eprintln!(
                "pty-host: TIOCSWINSZ failed: {}",
                io::Error::last_os_error()
            );
            return;
        }

        // Explicitly send SIGWINCH to the foreground process group.
        // TIOCSWINSZ should trigger this automatically via the kernel, but
        // some programs (NeoVim/libuv) don't always catch the implicit signal.
        // tcgetpgrp on the master fd returns the slave's foreground pgrp.
        let fg_pgrp = libc::tcgetpgrp(master_fd);
        if fg_pgrp > 0 {
            libc::kill(-fg_pgrp, libc::SIGWINCH);
        }
    }
}

// ── Frame helpers ───────────────────────────────────────────────────

/// Largest batch the reader thread sends, and the most the async task
/// coalesces before processing one broadcast pass.
const PTY_DRAIN_CAP: usize = 256 * 1024;

/// Read the PTY master on a dedicated thread with level-triggered poll(2) and
/// deliver batches over a bounded channel. The channel closing means EOF.
///
/// The channel holds a single batch on purpose. While the session task is
/// processing one batch, the thread blocks and the pty fills behind it, so the
/// next read is large, which is how the old readiness loop behaved. A deeper
/// channel lets the thread drain the pty 1KB at a time as the app writes; the
/// app and reader then ping-pong and a sustained flood runs ~50% slower
/// (measured: 38.5s vs 25.5s for 12MB). An idle session still gets its first
/// byte immediately, so keystroke latency is unchanged.
fn spawn_pty_reader(fd: RawFd) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(1);
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    std::thread::Builder::new()
        .name("pty-reader".into())
        .spawn(move || {
            let mut buf = vec![0u8; 65536];
            loop {
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                if rc < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return;
                }
                let hung_up = pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
                let mut batch: Vec<u8> = Vec::new();
                let mut eof = false;
                loop {
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                    if n > 0 {
                        batch.extend_from_slice(&buf[..n as usize]);
                        if batch.len() >= PTY_DRAIN_CAP {
                            break;
                        }
                    } else if n == 0 {
                        eof = true;
                        break;
                    } else {
                        let err = io::Error::last_os_error();
                        match err.kind() {
                            io::ErrorKind::Interrupted => continue,
                            // Nothing pending. After a hangup that means the slave
                            // side is gone; otherwise wait for the next poll.
                            io::ErrorKind::WouldBlock => {
                                eof = hung_up && batch.is_empty();
                                break;
                            }
                            // EIO once the child side closes (Linux), or a real error
                            _ => {
                                eof = true;
                                break;
                            }
                        }
                    }
                }
                if !batch.is_empty() && tx.blocking_send(batch).is_err() {
                    return; // session task is gone
                }
                if eof {
                    return; // dropping tx tells the session task
                }
            }
        })
        .expect("failed to spawn pty reader thread");
    rx
}

fn encode_frame(payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

// ── Shared state ────────────────────────────────────────────────────

type ClientWriter = Arc<Mutex<OwnedWriteHalf>>;

struct SharedState {
    output_buffer: OutputBuffer,
    meta: SessionMeta,
    meta_dirty: bool,
    session_active: bool,
    exit_code: Option<i32>,
    throughput: ThroughputTracker,
    title: Option<String>,
    /// Set by SET_TITLE; the OSC title branch is skipped while true.
    title_pinned: bool,
    /// Tracks whether metrics are currently broadcasting (non-zero activity).
    /// Stops broadcasting when all three bps values hit 0.
    last_metrics_nonzero: bool,
    sparkline: SparklineRing,
    /// Live client sockets (browser, CLI, server monitor). Feeds the
    /// Done/Idle transition in the agent state classifier.
    clients_attached: usize,
}

impl SharedState {
    /// Clear scrollback: reset the ring buffer AND the reported output size.
    ///
    /// Two distinct counters are involved:
    /// - `output_buffer.total_written` is the monotonic RESUME/SYNC offset and is
    ///   intentionally NOT reset (clients depend on it for delta replay).
    /// - `meta.total_bytes_written` drives the user-visible "output size" reported
    ///   via SESSION_METRICS; resetting it to 0 makes the reported size drop toward
    ///   zero after a clear, which is the whole point of the feature.
    fn clear_scrollback(&mut self) {
        self.output_buffer.clear();
        self.meta.total_bytes_written = 0.0;
        self.meta_dirty = true;
    }
}

// ── Main ────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().collect();
    // relay-pty-host --print-argv <pid>: the process's exact argv as a JSON
    // array, for `relay park` on macOS where `ps` cannot keep word boundaries.
    if args.len() == 3 && args[1] == "--print-argv" {
        match args[2].parse::<i32>().ok().and_then(process_argv) {
            Some(argv) => {
                println!("{}", serde_json::to_string(&argv).unwrap());
                process::exit(0);
            }
            None => process::exit(1),
        }
    }
    // relay-pty-host <id> <cols> <rows> <cwd> <command> [args...]
    if args.len() < 6 {
        eprintln!("Usage: relay-pty-host <id> <cols> <rows> <cwd> <command> [args...]");
        process::exit(1);
    }

    let id = &args[1];
    let cols: u16 = args[2].parse().unwrap_or(80);
    let rows: u16 = args[3].parse().unwrap_or(24);
    let cwd_arg = &args[4];
    let command = &args[5];
    let raw_args: Vec<String> = args[6..].to_vec();

    // Check for --login flag: signals that spawn_pty should use the "-<basename>"
    // argv[0] convention (like iTerm2/tmux) to make the shell a login shell.
    // Strip --login from the args passed to the child process.
    let login = raw_args.iter().any(|a| a == "--login");
    let cmd_args: Vec<String> = raw_args.iter().filter(|a| *a != "--login").cloned().collect();

    // Display command from env vars (set by pty-manager for login-shell wrapping)
    let display_command = env::var("RELAY_ORIG_COMMAND").unwrap_or_else(|_| command.clone());
    let display_args: Vec<String> = env::var("RELAY_ORIG_ARGS")
        .ok()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_else(|| cmd_args.clone());
    // Clean up env vars so they don't leak into the child process
    env::remove_var("RELAY_ORIG_COMMAND");
    env::remove_var("RELAY_ORIG_ARGS");

    // Ensure RELAY_SESSION_ID is set so the child shell can identify its
    // session (e.g. `relay info`). For CLI spawns the parent already sets
    // this, but web-spawned sessions don't — so we set it unconditionally.
    env::set_var("RELAY_SESSION_ID", id);

    let home = env::var("HOME").unwrap_or_else(|_| "/".to_string());
    let data_dir = PathBuf::from(&home).join(".relay-tty");
    let sockets_dir = data_dir.join("sockets");
    let sessions_dir = data_dir.join("sessions");
    fs::create_dir_all(&sockets_dir).ok();
    fs::create_dir_all(&sessions_dir).ok();

    let socket_path = sockets_dir.join(format!("{}.sock", id));
    let session_path = sessions_dir.join(format!("{}.json", id));

    // Clean up stale socket from previous crash
    let _ = fs::remove_file(&socket_path);

    let cwd = if cwd_arg.is_empty() {
        home.clone()
    } else {
        cwd_arg.to_string()
    };

    // Spawn PTY
    let (master_fd, child_pid) = match spawn_pty(command, &cmd_args, cols, rows, &cwd, login) {
        Ok(v) => v,
        Err(err) => {
            eprintln!(
                "pty-host: failed to spawn \"{}\": {}",
                display_command, err
            );
            let now = now_millis();
            let error_meta = SessionMeta {
                id: id.clone(),
                command: display_command,
                args: display_args,
                cwd,
                created_at: now,
                last_activity: now,
                status: "exited".to_string(),
                exit_code: Some(127),
                exited_at: Some(now),
                cols,
                rows,
                pid: process::id(),
                started_at: iso_now(),
                total_bytes_written: 0.0,
                last_active_at: iso_now(),
                bytes_per_second: 0.0,
                title: None,
                title_pinned: false,
                error: Some(err.to_string()),
                bps1: 0.0,
                bps5: 0.0,
                bps15: 0.0,
                foreground_process: None,
            agent_state: AgentState::Idle,
            agent_state_changed_at: 0,
            foreground_pid: None,
            last_input_at: 0,
            parked: None,
            keep: false,
            };
            let _ = fs::write(&session_path, serde_json::to_string(&error_meta).unwrap());
            process::exit(127);
        }
    };

    let master_raw_fd = master_fd.as_raw_fd();

    // Ignore SIGHUP -- we're detached
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }

    // Write initial session metadata
    let now = now_millis();
    let meta = SessionMeta {
        id: id.clone(),
        command: display_command,
        args: display_args,
        cwd,
        created_at: now,
        last_activity: now,
        status: "running".to_string(),
        exit_code: None,
        exited_at: None,
        cols,
        rows,
        pid: process::id(),
        started_at: iso_now(),
        total_bytes_written: 0.0,
        last_active_at: iso_now(),
        bytes_per_second: 0.0,
        title: None,
        title_pinned: false,
        error: None,
        bps1: 0.0,
        bps5: 0.0,
        bps15: 0.0,
        foreground_process: None,
        agent_state: AgentState::Idle,
        agent_state_changed_at: now,
        foreground_pid: None,
        last_input_at: 0,
        parked: None,
        keep: false,
    };
    let _ = fs::write(&session_path, serde_json::to_string(&meta).unwrap());

    // Shared state
    let state = Arc::new(RwLock::new(SharedState {
        output_buffer: OutputBuffer::new(BUFFER_SIZE),
        meta,
        meta_dirty: false,
        session_active: true,
        exit_code: None,
        throughput: ThroughputTracker::new(),
        title: None,
        title_pinned: false,
        last_metrics_nonzero: false,
        sparkline: SparklineRing::new(),
        clients_attached: 0,
    }));

    // Broadcast channel for sending frames to all connected clients
    let (broadcast_tx, _) = broadcast::channel::<Vec<u8>>(256);

    // Monotonic client ID counter for log messages
    static CLIENT_COUNTER: AtomicU64 = AtomicU64::new(1);

    // Channel for input data from clients -> PTY
    let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>(256);

    // Channel for resize requests from clients
    let (resize_tx, mut resize_rx) = mpsc::channel::<(u16, u16)>(16);

    // Channel for detach signals from clients (SIGHUP foreground process group)
    let (detach_tx, mut detach_rx) = mpsc::channel::<()>(4);

    // Channel for clear scrollback requests from clients
    let (clear_tx, mut clear_rx) = mpsc::channel::<()>(4);

    // Channel for SET_TITLE (empty string unpins)
    let (title_tx, mut title_rx) = mpsc::channel::<String>(4);

    // Channel for SIGNAL (signal number for the foreground process group)
    let (signal_tx, mut signal_rx) = mpsc::channel::<i32>(4);

    // Channel for SET_META (JSON patch of client-owned metadata fields)
    let (meta_tx, mut meta_rx) = mpsc::channel::<Vec<u8>>(4);

    // Epoch millis of the last keystroke from any client. Written lock-free
    // on the input path (keystroke latency is a parity guarantee) and copied
    // into meta by the 1s metrics task.
    let last_input_at = Arc::new(AtomicU64::new(0));

    // Create Unix socket listener
    let std_listener = StdUnixListener::bind(&socket_path)
        .unwrap_or_else(|e| {
            eprintln!("pty-host: failed to bind socket: {}", e);
            process::exit(1);
        });
    std_listener.set_nonblocking(true).ok();
    let listener = UnixListener::from_std(std_listener).unwrap();

    // ── SIGTERM handler ─────────────────────────────────────────────
    let state_sigterm = Arc::clone(&state);
    let session_path_sigterm = session_path.clone();
    let socket_path_sigterm = socket_path.clone();
    tokio::spawn(async move {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to set up SIGTERM handler")
            .recv()
            .await;

        // Kill child process
        unsafe {
            libc::kill(child_pid, libc::SIGTERM);
        }

        // Update metadata
        {
            let mut s = state_sigterm.write().await;
            s.meta.status = "exited".to_string();
            s.meta.exit_code = Some(-1);
            s.meta.exited_at = Some(now_millis());
            atomic_write_json(&session_path_sigterm, &s.meta);
        }

        let _ = fs::remove_file(&socket_path_sigterm);
        process::exit(0);
    });

    // ── PTY read task ───────────────────────────────────────────────
    // Read from the master fd and broadcast to clients.
    let state_pty = Arc::clone(&state);
    let broadcast_tx_pty = broadcast_tx.clone();
    let session_path_pty = session_path.clone();
    // The PTY master is read on a dedicated thread rather than through tokio's
    // readiness events. On macOS, kqueue can drop the readability edge for a
    // pty master under load: data sits in the pty, readable() never wakes, the
    // app blocks writing to the full pty, and the session's output freezes for
    // good. poll(2) is level-triggered, so it cannot miss data that is already
    // waiting. The fd stays non-blocking (the input writer shares it).
    let pty_chunks = spawn_pty_reader(master_raw_fd);
    let mut pty_read_handle = tokio::spawn(async move {
        let mut pty_chunks = pty_chunks;
        let mut osc_extractor = OscExtractor::new();

        // Reusable accumulator: a burst that arrives as several chunks (fzf
        // Ctrl+R initial render, TUI startup) is processed and broadcast in
        // one pass, reducing lock acquisitions and WS frames from N to 1.
        let mut drain_buf: Vec<u8> = Vec::new();

        loop {
            // None: the reader thread saw EOF (or an error) and hung up.
            let Some(first) = pty_chunks.recv().await else {
                break;
            };
            drain_buf.clear();
            drain_buf.extend_from_slice(&first);
            while drain_buf.len() < PTY_DRAIN_CAP {
                match pty_chunks.try_recv() {
                    Ok(more) => drain_buf.extend_from_slice(&more),
                    Err(_) => break,
                }
            }
            let data = &drain_buf[..];

            // Parse OSC title (ignored while a SET_TITLE pin is active)
            if let Some(new_title) = parse_osc_title(data) {
                let mut s = state_pty.write().await;
                let title_changed =
                    !s.title_pinned && s.title.as_deref() != Some(&new_title);
                if title_changed {
                    s.title = Some(new_title.clone());
                    s.meta.title = Some(new_title.clone());
                    s.meta_dirty = true;
                    // Immediate flush for title changes (for discovery)
                    atomic_write_json(&session_path_pty, &s.meta);
                    s.meta_dirty = false;
                    drop(s);

                    // Broadcast TITLE
                    let mut title_msg = vec![WS_MSG_TITLE];
                    title_msg.extend_from_slice(new_title.as_bytes());
                    let _ = broadcast_tx_pty.send(encode_frame(&title_msg));
                }
            }

            // Parse OSC 7 CWD notification
            if let Some(new_cwd) = parse_osc7_cwd(data) {
                let mut s = state_pty.write().await;
                if s.meta.cwd != new_cwd {
                    s.meta.cwd = new_cwd;
                    s.meta_dirty = true;
                }
            }

            // Extract OSC sequences (stateful across read boundaries)
            let osc_result = osc_extractor.feed(data);
            for notif in &osc_result.notifications {
                let mut notif_msg = vec![WS_MSG_NOTIFICATION];
                notif_msg.extend_from_slice(notif.as_bytes());
                let _ = broadcast_tx_pty.send(encode_frame(&notif_msg));
            }
            for clip_text in &osc_result.clipboard_texts {
                let mut clip_msg = vec![WS_MSG_CLIPBOARD];
                clip_msg.extend_from_slice(clip_text.as_bytes());
                let _ = broadcast_tx_pty.send(encode_frame(&clip_msg));
            }
            let cleaned = osc_result.cleaned;
            for img in &osc_result.inline_images {
                // IMAGE message format:
                // [0x17][4B id_len BE][id UTF-8][mime UTF-8 NUL-terminated][raw image bytes]
                let id_bytes = img.id.as_bytes();
                let mime_bytes = img.mime.as_bytes();
                let msg_len = 1 + 4 + id_bytes.len() + mime_bytes.len() + 1 + img.data.len();
                let mut img_msg = Vec::with_capacity(msg_len);
                img_msg.push(WS_MSG_IMAGE);
                img_msg.extend_from_slice(&(id_bytes.len() as u32).to_be_bytes());
                img_msg.extend_from_slice(id_bytes);
                img_msg.extend_from_slice(mime_bytes);
                img_msg.push(0); // NUL terminator for MIME
                img_msg.extend_from_slice(&img.data);
                let _ = broadcast_tx_pty.send(encode_frame(&img_msg));
            }

            if !cleaned.is_empty() {
                // Update state
                {
                    let mut s = state_pty.write().await;
                    let data_time = now_millis();
                    let byte_len = cleaned.len();

                    s.output_buffer.write(&cleaned);
                    s.meta.last_activity = data_time;
                    s.meta.total_bytes_written += byte_len as f64;
                    s.meta.last_active_at = iso_now();
                    s.throughput.record(byte_len);
                    s.meta.bytes_per_second = s.throughput.bps1();
                    s.meta_dirty = true;

                    // Transition idle -> active
                    if !s.session_active {
                        s.session_active = true;
                        let state_msg = vec![WS_MSG_SESSION_STATE, 0x01];
                        let _ = broadcast_tx_pty.send(encode_frame(&state_msg));
                    }
                }

                // Broadcast DATA to all clients
                let mut data_msg = Vec::with_capacity(1 + cleaned.len());
                data_msg.push(WS_MSG_DATA);
                data_msg.extend_from_slice(&cleaned);
                let _ = broadcast_tx_pty.send(encode_frame(&data_msg));
            }
        }

        // PTY EOF -- wait for child to exit
        let mut status: libc::c_int = 0;
        unsafe {
            libc::waitpid(child_pid, &mut status, 0);
        }

        let code = if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            -1
        };

        // Broadcast EXIT
        let mut exit_msg = vec![WS_MSG_EXIT, 0, 0, 0, 0];
        exit_msg[1..5].copy_from_slice(&(code as i32).to_be_bytes());
        let _ = broadcast_tx_pty.send(encode_frame(&exit_msg));

        // Update metadata
        {
            let mut s = state_pty.write().await;
            s.exit_code = Some(code);
            s.meta.status = "exited".to_string();
            s.meta.exit_code = Some(code);
            s.meta.exited_at = Some(now_millis());
            s.meta_dirty = true;
            atomic_write_json(&session_path_pty, &s.meta);
            s.meta_dirty = false;
        }

        code
    });

    // ── PTY writer: input from clients -> PTY ───────────────────────
    spawn_pty_writer(master_raw_fd, input_rx);

    // ── Resize task ─────────────────────────────────────────────────
    let state_resize = Arc::clone(&state);
    let broadcast_tx_resize = broadcast_tx.clone();
    tokio::spawn(async move {
        while let Some((new_cols, new_rows)) = resize_rx.recv().await {
            let s = state_resize.read().await;
            if s.meta.cols == new_cols && s.meta.rows == new_rows {
                continue; // Skip redundant resize — avoids SIGWINCH → full TUI redraw
            }
            drop(s);
            resize_pty(master_raw_fd, new_cols, new_rows);
            let mut s = state_resize.write().await;
            s.meta.cols = new_cols;
            s.meta.rows = new_rows;
            s.meta_dirty = true;
            s.output_buffer.notify_resize();

            // Broadcast RESIZE to all clients so read-only viewers stay in sync
            let mut resize_msg = vec![WS_MSG_RESIZE, 0, 0, 0, 0];
            resize_msg[1..3].copy_from_slice(&new_cols.to_be_bytes());
            resize_msg[3..5].copy_from_slice(&new_rows.to_be_bytes());
            let _ = broadcast_tx_resize.send(encode_frame(&resize_msg));
        }
    });

    // ── Detach handler: SIGHUP foreground process group ─────────────
    // When a CLI client sends DETACH (Ctrl+] detach), we SIGHUP the
    // foreground process group in the PTY — but only if it differs from
    // the shell (child_pid). This kills TUIs (Claude Code, vim, htop)
    // so the shell prompt returns, matching real terminal close behavior.
    tokio::spawn(async move {
        while let Some(()) = detach_rx.recv().await {
            let fg_pgrp = unsafe { libc::tcgetpgrp(master_raw_fd) };
            if fg_pgrp > 0 && fg_pgrp != child_pid {
                // Foreground process group differs from the shell — SIGHUP it
                unsafe {
                    libc::kill(-fg_pgrp, libc::SIGHUP);
                }
            }
        }
    });

    // ── Clear scrollback handler ────────────────────────────────────
    let state_clear = Arc::clone(&state);
    let broadcast_tx_clear = broadcast_tx.clone();
    tokio::spawn(async move {
        while let Some(()) = clear_rx.recv().await {
            let mut s = state_clear.write().await;
            // Reset ring buffer + reported output size (total_bytes_written -> 0).
            // output_buffer.total_written stays monotonic for the RESUME/SYNC contract.
            s.clear_scrollback();
            // Broadcast CLEAR_SCROLLBACK to all clients so they call term.clear()
            // and reset their displayed output size to zero.
            let clear_msg = vec![WS_MSG_CLEAR_SCROLLBACK];
            let _ = broadcast_tx_clear.send(encode_frame(&clear_msg));
            // Broadcast SYNC with current total_written so all clients update their byte offset
            let tw = s.output_buffer.total_written;
            let mut sync_msg = vec![WS_MSG_SYNC];
            sync_msg.extend_from_slice(&tw.to_be_bytes());
            let _ = broadcast_tx_clear.send(encode_frame(&sync_msg));
            // Broadcast a SESSION_METRICS frame immediately so the reported output
            // size drops to zero even on an idle session (where the periodic metrics
            // loop would otherwise stay silent). bps values are left as-is.
            let bps1 = s.meta.bps1;
            let bps5 = s.meta.bps5;
            let bps15 = s.meta.bps15;
            let total = s.meta.total_bytes_written;
            let mut metrics_msg = Vec::with_capacity(33);
            metrics_msg.push(WS_MSG_SESSION_METRICS);
            metrics_msg.extend_from_slice(&bps1.to_be_bytes());
            metrics_msg.extend_from_slice(&bps5.to_be_bytes());
            metrics_msg.extend_from_slice(&bps15.to_be_bytes());
            metrics_msg.extend_from_slice(&total.to_be_bytes());
            let _ = broadcast_tx_clear.send(encode_frame(&metrics_msg));
        }
    });

    // ── SET_TITLE handler: user-pinned title ────────────────────────
    let state_title = Arc::clone(&state);
    let broadcast_tx_title = broadcast_tx.clone();
    let session_path_title = session_path.clone();
    tokio::spawn(async move {
        while let Some(title) = title_rx.recv().await {
            let mut s = state_title.write().await;
            if title.is_empty() {
                // Unpin: keep the current title, let the next OSC overwrite it.
                s.title_pinned = false;
                s.meta.title_pinned = false;
                atomic_write_json(&session_path_title, &s.meta);
                s.meta_dirty = false;
                continue;
            }
            s.title = Some(title.clone());
            s.meta.title = Some(title.clone());
            s.title_pinned = true;
            s.meta.title_pinned = true;
            atomic_write_json(&session_path_title, &s.meta);
            s.meta_dirty = false;
            drop(s);

            let mut title_msg = vec![WS_MSG_TITLE];
            title_msg.extend_from_slice(title.as_bytes());
            let _ = broadcast_tx_title.send(encode_frame(&title_msg));
        }
    });

    // ── SET_META handler: client-owned metadata (parked, keep) ──────
    let state_meta = Arc::clone(&state);
    let session_path_meta = session_path.clone();
    tokio::spawn(async move {
        while let Some(raw) = meta_rx.recv().await {
            let mut s = state_meta.write().await;
            if apply_meta_patch(&mut s.meta, &raw) {
                atomic_write_json(&session_path_meta, &s.meta);
                s.meta_dirty = false;
            }
        }
    });

    // ── SIGNAL handler: deliver to the foreground process group ─────
    tokio::spawn(async move {
        while let Some(sig) = signal_rx.recv().await {
            // Out-of-range numbers are rejected by kill() with EINVAL.
            if sig <= 0 {
                continue;
            }
            let fg_pgrp = unsafe { libc::tcgetpgrp(master_raw_fd) };
            let target = if fg_pgrp > 0 { fg_pgrp } else { child_pid };
            unsafe {
                libc::kill(-target, sig);
            }
        }
    });

    // ── Periodic JSON flush (every 5s) ──────────────────────────────
    let state_json = Arc::clone(&state);
    let session_path_json = session_path.clone();
    tokio::spawn(async move {
        let mut interval = time::interval(Duration::from_millis(JSON_WRITE_INTERVAL_MS));
        loop {
            interval.tick().await;

            // Poll shell process CWD — works even without OSC 7 support.
            // Query the shell (child_pid) since it tracks `cd` changes.
            let polled_cwd = get_process_cwd(child_pid);

            let mut s = state_json.write().await;

            // Update CWD if the polled value differs from metadata
            // (OSC 7 updates take priority since they fire immediately,
            // but this catches shells that don't emit OSC 7)
            if let Some(ref new_cwd) = polled_cwd {
                if s.meta.cwd != *new_cwd {
                    s.meta.cwd = new_cwd.clone();
                    s.meta_dirty = true;
                }
            }

            // foreground_process is refreshed by the 1s metrics task.
            if s.meta_dirty {
                // Update bps values before flush
                s.meta.bps1 = s.throughput.bps1();
                s.meta.bps5 = s.throughput.bps5();
                s.meta.bps15 = s.throughput.bps15();
                s.meta.bytes_per_second = s.meta.bps1;
                atomic_write_json(&session_path_json, &s.meta);
                s.meta_dirty = false;
            }
            if s.exit_code.is_some() {
                break;
            }
        }
    });

    // ── Idle timer task ─────────────────────────────────────────────
    let state_idle = Arc::clone(&state);
    let broadcast_tx_idle = broadcast_tx.clone();
    tokio::spawn(async move {
        let mut interval = time::interval(Duration::from_millis(5_000));
        loop {
            interval.tick().await;
            let mut s = state_idle.write().await;
            if s.exit_code.is_some() {
                break;
            }
            let idle_ms = now_millis() - s.meta.last_activity;
            if s.session_active && idle_ms >= IDLE_TIMEOUT_MS {
                s.session_active = false;
                s.meta_dirty = true;
                let state_msg = vec![WS_MSG_SESSION_STATE, 0x00];
                let _ = broadcast_tx_idle.send(encode_frame(&state_msg));
            }
        }
    });

    // ── Metrics + agent state task (every 1s) ───────────────────────
    let state_metrics = Arc::clone(&state);
    let broadcast_tx_metrics = broadcast_tx.clone();
    let session_path_metrics = session_path.clone();
    let last_input_at_metrics = Arc::clone(&last_input_at);
    tokio::spawn(async move {
        let mut interval = time::interval(Duration::from_millis(METRICS_INTERVAL_MS));
        // Track whether we previously had sustained activity (for idle notification)
        let mut prev_bps5_above_threshold = false;

        loop {
            interval.tick().await;

            // Foreground process lookup (outside the lock; two cheap syscalls).
            // The 5s JSON task reads the stored value instead of asking again.
            let fg_pgrp = unsafe { libc::tcgetpgrp(master_raw_fd) };
            let fg_process = if fg_pgrp > 0 && fg_pgrp != child_pid {
                get_process_name(fg_pgrp)
            } else {
                None
            };
            let fg_pid = if fg_process.is_some() { Some(fg_pgrp) } else { None };
            let input_at = last_input_at_metrics.load(Ordering::Relaxed);

            let mut s = state_metrics.write().await;
            if s.exit_code.is_some() {
                break;
            }

            // Written immediately: `relay unpark` refuses unless the shell is
            // in front, so a 5s-stale foregroundPid would refuse a fresh park.
            if s.meta.foreground_process != fg_process || s.meta.foreground_pid != fg_pid {
                s.meta.foreground_process = fg_process;
                s.meta.foreground_pid = fg_pid;
                atomic_write_json(&session_path_metrics, &s.meta);
                s.meta_dirty = false;
            }
            if input_at > s.meta.last_input_at {
                s.meta.last_input_at = input_at;
                s.meta_dirty = true;
            }

            let bps1 = s.throughput.bps1();
            let bps5 = s.throughput.bps5();
            let bps15 = s.throughput.bps15();
            let total = s.meta.total_bytes_written;

            // Update meta fields
            s.meta.bps1 = bps1;
            s.meta.bps5 = bps5;
            s.meta.bps15 = bps15;
            s.meta.bytes_per_second = bps1;
            s.sparkline.push(bps1);

            // Agent state: written to disk immediately on change so
            // `relay wait` and push triggers see it without the 5s flush.
            let tail = strip_ansi(&s.output_buffer.tail(AGENT_TAIL_BYTES));
            let next_state = classify(&Observation {
                foreground_process: s.meta.foreground_process.as_deref(),
                bps1,
                tail: &tail,
                clients_attached: s.clients_attached,
                previous: s.meta.agent_state,
            });
            if next_state != s.meta.agent_state {
                s.meta.agent_state = next_state;
                s.meta.agent_state_changed_at = now_millis();
                s.meta_dirty = true;
                atomic_write_json(&session_path_metrics, &s.meta);
                s.meta_dirty = false;
            }

            let any_nonzero = bps1 >= 0.5 || bps5 >= 0.5 || bps15 >= 0.5;

            // Only broadcast when there's activity or decay (transition to zero)
            if any_nonzero || s.last_metrics_nonzero {
                s.last_metrics_nonzero = any_nonzero;

                // Build SESSION_METRICS frame: [type(1)] [bps1(8)] [bps5(8)] [bps15(8)] [totalBytes(8)]
                let mut metrics_msg = Vec::with_capacity(33);
                metrics_msg.push(WS_MSG_SESSION_METRICS);
                metrics_msg.extend_from_slice(&bps1.to_be_bytes());
                metrics_msg.extend_from_slice(&bps5.to_be_bytes());
                metrics_msg.extend_from_slice(&bps15.to_be_bytes());
                metrics_msg.extend_from_slice(&total.to_be_bytes());
                let _ = broadcast_tx_metrics.send(encode_frame(&metrics_msg));
            }

            // Idle notification: when bps1 decays to 0 after sustained activity (bps5 > 100)
            let bps5_above_threshold = bps5 > 100.0;
            if prev_bps5_above_threshold && bps1 < 1.0 && !bps5_above_threshold {
                // Sustained activity has stopped -- send notification
                let msg_text = "Session idle";
                let mut notif_msg = vec![WS_MSG_NOTIFICATION];
                notif_msg.extend_from_slice(msg_text.as_bytes());
                let _ = broadcast_tx_metrics.send(encode_frame(&notif_msg));
            }
            prev_bps5_above_threshold = bps5_above_threshold;

            drop(s);
        }
    });

    // ── Accept client connections ────────────────────────────────────
    let state_accept = Arc::clone(&state);
    let broadcast_tx_accept = broadcast_tx.clone();

    loop {
        tokio::select! {
            result = listener.accept() => {
                match result {
                    Ok((stream, _)) => {
                        let (reader, writer) = stream.into_split();
                        let writer = Arc::new(Mutex::new(writer));
                        let state_client = Arc::clone(&state_accept);
                        let state_detach = Arc::clone(&state_accept);
                        let input_tx = input_tx.clone();
                        let resize_tx = resize_tx.clone();
                        let mut broadcast_rx = broadcast_tx_accept.subscribe();
                        let writer_broadcast = Arc::clone(&writer);
                        let client_num = CLIENT_COUNTER.fetch_add(1, Ordering::Relaxed);

                        // Spawn broadcast forwarder for this client
                        let broadcast_handle = tokio::spawn(async move {
                            let mut last_lag_log = tokio::time::Instant::now() - Duration::from_secs(10);
                            let mut total_lagged: u64 = 0;
                            loop {
                                match broadcast_rx.recv().await {
                                    Ok(frame) => {
                                        let mut w = writer_broadcast.lock().await;
                                        if w.write_all(&frame).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(broadcast::error::RecvError::Lagged(n)) => {
                                        total_lagged += n;
                                        let now = tokio::time::Instant::now();
                                        if now.duration_since(last_lag_log) >= Duration::from_secs(5) {
                                            eprintln!(
                                                "pty-host: client {} dropped {} broadcast frame(s) (total: {})",
                                                client_num, n, total_lagged
                                            );
                                            last_lag_log = now;
                                        }
                                        // Continue — client recovers on next frame
                                    }
                                    Err(broadcast::error::RecvError::Closed) => break,
                                }
                            }
                        });

                        // Spawn client reader
                        let writer_client = Arc::clone(&writer);
                        let detach_tx = detach_tx.clone();
                        let clear_tx = clear_tx.clone();
                        let title_tx = title_tx.clone();
                        let signal_tx = signal_tx.clone();
                        let meta_tx = meta_tx.clone();
                        let last_input_at = Arc::clone(&last_input_at);
                        tokio::spawn(async move {
                            let control = ClientControl {
                                input_tx,
                                resize_tx,
                                detach_tx,
                                clear_tx,
                                title_tx,
                                signal_tx,
                                meta_tx,
                                last_input_at,
                            };
                            let counted = handle_client(reader, writer_client, state_client, &control).await;
                            broadcast_handle.abort();
                            if counted {
                                let mut s = state_detach.write().await;
                                s.clients_attached = s.clients_attached.saturating_sub(1);
                            }
                        });
                    }
                    Err(_) => continue,
                }
            }
            exit_code = &mut pty_read_handle => {
                // PTY process exited -- wait briefly for clients to receive exit frame
                tokio::time::sleep(Duration::from_secs(1)).await;
                let _ = fs::remove_file(&socket_path);
                let code = exit_code.unwrap_or(-1);
                process::exit(if code >= 0 { 0 } else { 1 });
            }
        }
    }
}

// ── Client handler ──────────────────────────────────────────────────

/// Senders for every client-to-host control message, one bundle per client.
struct ClientControl {
    input_tx: mpsc::Sender<Vec<u8>>,
    resize_tx: mpsc::Sender<(u16, u16)>,
    detach_tx: mpsc::Sender<()>,
    clear_tx: mpsc::Sender<()>,
    title_tx: mpsc::Sender<String>,
    signal_tx: mpsc::Sender<i32>,
    meta_tx: mpsc::Sender<Vec<u8>>,
    last_input_at: Arc<AtomicU64>,
}

/// Serve one client socket until it disconnects. Returns whether the client
/// was counted in `clients_attached` (observers are not) so the caller can
/// decrement symmetrically.
async fn handle_client(
    mut reader: tokio::net::unix::OwnedReadHalf,
    writer: ClientWriter,
    state: Arc<RwLock<SharedState>>,
    control: &ClientControl,
) -> bool {
    // Wait for RESUME or timeout for full replay
    let mut pending = Vec::new();
    let mut resume_handled = false;
    let mut observer = false;

    // Read initial data with timeout
    let resume_result = tokio::time::timeout(
        Duration::from_millis(RESUME_TIMEOUT_MS),
        read_first_message(&mut reader, &mut pending),
    )
    .await;

    match resume_result {
        Ok(Some((msg_type, data))) => {
            if msg_type == WS_MSG_RESUME {
                resume_handled = true;
                handle_resume(&writer, &state, &data).await;
            } else if msg_type == WS_MSG_OBSERVE {
                // Observer (server monitor, gallery, plugins): live broadcasts
                // only, no replay/SYNC, and not a viewer for the Done rule.
                resume_handled = true;
                observer = true;
            } else if msg_type == WS_MSG_SPARKLINE_REQUEST {
                // Query-only client (server's fetchSparkline opens a fresh socket
                // and asks immediately). Answer it directly -- a full replay here
                // would gzip the whole ring buffer for a client that discards it.
                resume_handled = true;
                send_sparkline_history(&writer, &state).await;
            } else {
                // Not a RESUME -- send full replay first, then process this message
                send_full_replay(&writer, &state).await;
                resume_handled = true;
                process_client_message(msg_type, &data, control).await;
            }
        }
        Ok(None) => {
            // Client disconnected
            return false;
        }
        Err(_) => {
            // Timeout -- send full replay
        }
    }

    if !resume_handled {
        send_full_replay(&writer, &state).await;
    }

    if !observer {
        state.write().await.clients_attached += 1;
    }

    // Send exit if already exited
    {
        let s = state.read().await;
        if let Some(code) = s.exit_code {
            let mut exit_msg = vec![WS_MSG_EXIT, 0, 0, 0, 0];
            exit_msg[1..5].copy_from_slice(&(code as i32).to_be_bytes());
            let frame = encode_frame(&exit_msg);
            let mut w = writer.lock().await;
            let _ = w.write_all(&frame).await;
        }
    }

    // Continue reading client messages. Frames are parsed before each read
    // because the handshake read can leave complete frames in `pending`
    // (OBSERVE + SET_TITLE from a client that sends and hangs up).
    let mut read_buf = vec![0u8; 65536];
    loop {
        while pending.len() >= 4 {
            let msg_len =
                u32::from_be_bytes([pending[0], pending[1], pending[2], pending[3]]) as usize;
            if pending.len() < 4 + msg_len {
                break;
            }

            let payload = pending[4..4 + msg_len].to_vec();
            pending = pending[4 + msg_len..].to_vec();

            if payload.is_empty() {
                continue;
            }

            let msg_type = payload[0];
            let data = &payload[1..];

            if msg_type == WS_MSG_SPARKLINE_REQUEST {
                send_sparkline_history(&writer, &state).await;
            } else {
                process_client_message(msg_type, data, control).await;
            }
        }

        let n = match reader.read(&mut read_buf).await {
            Ok(0) => break, // Disconnected
            Ok(n) => n,
            Err(_) => break,
        };
        pending.extend_from_slice(&read_buf[..n]);
    }

    !observer
}

/// Reply to SPARKLINE_REQUEST with the bps1 ring buffer history.
async fn send_sparkline_history(writer: &ClientWriter, state: &Arc<RwLock<SharedState>>) {
    let s = state.read().await;
    let mut resp = Vec::with_capacity(1 + 2 + s.sparkline.len() * 8);
    resp.push(WS_MSG_SPARKLINE_HISTORY);
    resp.extend_from_slice(&s.sparkline.encode());
    drop(s);
    let frame = encode_frame(&resp);
    let mut w = writer.lock().await;
    let _ = w.write_all(&frame).await;
}

async fn read_first_message(
    reader: &mut tokio::net::unix::OwnedReadHalf,
    pending: &mut Vec<u8>,
) -> Option<(u8, Vec<u8>)> {
    let mut buf = vec![0u8; 65536];
    loop {
        // Check if we already have a complete frame
        if pending.len() >= 4 {
            let msg_len =
                u32::from_be_bytes([pending[0], pending[1], pending[2], pending[3]]) as usize;
            if pending.len() >= 4 + msg_len && msg_len > 0 {
                let payload = pending[4..4 + msg_len].to_vec();
                *pending = pending[4 + msg_len..].to_vec();
                return Some((payload[0], payload[1..].to_vec()));
            }
        }

        let n = match reader.read(&mut buf).await {
            Ok(0) => return None,
            Ok(n) => n,
            Err(_) => return None,
        };
        pending.extend_from_slice(&buf[..n]);
    }
}

/// Parse a RESUME payload.
///
/// - 8 bytes: `[offset f64 BE]` — legacy form, no tail limit (max_replay_bytes = 0.0).
/// - 16 bytes: `[offset f64 BE][max_replay_bytes f64 BE]` — when the server would
///   send a full replay, clamp it to the last `max_replay_bytes` bytes.
///
/// Returns `None` if the payload is malformed (< 8 bytes).
fn parse_resume(data: &[u8]) -> Option<(f64, f64)> {
    if data.len() < 8 {
        return None;
    }
    let offset = f64::from_be_bytes(data[..8].try_into().unwrap());
    let max_replay_bytes = if data.len() >= 16 {
        f64::from_be_bytes(data[8..16].try_into().unwrap())
    } else {
        0.0
    };
    Some((offset, max_replay_bytes))
}

/// Clamp full-replay data to the last `max_bytes` bytes.
///
/// After slicing the tail, skip forward past the first `\n` so the replay does
/// not start mid-escape-sequence or mid-UTF-8 (same idea as
/// `OutputBuffer::sanitize_start` on ring wrap). If the tail contains no `\n`,
/// return it as-is. `max_bytes <= 0` or a buffer already within the limit means
/// no clamping.
fn clamp_replay_tail(data: &[u8], max_bytes: f64) -> &[u8] {
    if max_bytes <= 0.0 || !max_bytes.is_finite() {
        return data;
    }
    let max = max_bytes as usize;
    if data.len() <= max {
        return data;
    }
    let tail = &data[data.len() - max..];
    match tail.iter().position(|&b| b == b'\n') {
        Some(pos) => &tail[pos + 1..],
        None => tail,
    }
}

async fn handle_resume(writer: &ClientWriter, state: &Arc<RwLock<SharedState>>, data: &[u8]) {
    let Some((client_offset, max_replay_bytes)) = parse_resume(data) else {
        // Malformed RESUME -- send full replay
        send_full_replay(writer, state).await;
        return;
    };

    let s = state.read().await;
    if client_offset <= 0.0 {
        // First connect -- full replay, clamped to the requested tail (if any)
        let buf_data = s.output_buffer.read();
        let replay = s.output_buffer.with_replay_preamble(clamp_replay_tail(&buf_data, max_replay_bytes));
        drop(s);
        send_replay(writer, state, &replay).await;
    } else {
        // Try delta replay
        match s.output_buffer.read_from(client_offset) {
            Some(delta) => {
                // Deltas are never clamped -- truncating a delta would corrupt
                // the byte-offset contract (client already has bytes up to offset).
                drop(s);
                send_replay(writer, state, &delta).await;
            }
            None => {
                // Offset too old -- full replay with cache reset signal
                let buf_data = s.output_buffer.read();
                let replay = s.output_buffer.with_replay_preamble(clamp_replay_tail(&buf_data, max_replay_bytes));
                drop(s);
                send_cache_reset(writer).await;
                send_replay(writer, state, &replay).await;
            }
        }
    }
}

/// Send SYNC(0.0) to tell the client its cached buffer is stale and must be discarded.
async fn send_cache_reset(writer: &ClientWriter) {
    let mut sync_msg = vec![0u8; 9];
    sync_msg[0] = WS_MSG_SYNC;
    // bytes 1..9 are already zero → f64 0.0
    let frame = encode_frame(&sync_msg);
    let mut w = writer.lock().await;
    let _ = w.write_all(&frame).await;
}

async fn send_full_replay(writer: &ClientWriter, state: &Arc<RwLock<SharedState>>) {
    let s = state.read().await;
    let buf_data = s.output_buffer.with_replay_preamble(&s.output_buffer.read());
    drop(s);
    send_replay(writer, state, &buf_data).await;
}

async fn send_replay(writer: &ClientWriter, state: &Arc<RwLock<SharedState>>, buf_data: &[u8]) {
    // Send current dimensions before replay so clients render at the correct size.
    // Uses RESIZE (0x01) server→client: [type(1)][cols(2 BE)][rows(2 BE)].
    {
        let s = state.read().await;
        let mut resize_msg = vec![WS_MSG_RESIZE, 0, 0, 0, 0];
        resize_msg[1..3].copy_from_slice(&s.meta.cols.to_be_bytes());
        resize_msg[3..5].copy_from_slice(&s.meta.rows.to_be_bytes());
        let frame = encode_frame(&resize_msg);
        let mut w = writer.lock().await;
        let _ = w.write_all(&frame).await;
    }

    // Strip terminal query sequences
    let cleaned = if !buf_data.is_empty() {
        strip_terminal_queries(buf_data)
    } else {
        Vec::new()
    };

    if !cleaned.is_empty() {
        if cleaned.len() >= GZIP_THRESHOLD {
            // Try gzip compression
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(&cleaned).ok();
            if let Ok(compressed) = encoder.finish() {
                if compressed.len() < cleaned.len() {
                    let mut msg = Vec::with_capacity(1 + compressed.len());
                    msg.push(WS_MSG_BUFFER_REPLAY_GZ);
                    msg.extend_from_slice(&compressed);
                    let frame = encode_frame(&msg);
                    let mut w = writer.lock().await;
                    let _ = w.write_all(&frame).await;
                } else {
                    // Compressed is larger -- send uncompressed
                    let mut msg = Vec::with_capacity(1 + cleaned.len());
                    msg.push(WS_MSG_BUFFER_REPLAY);
                    msg.extend_from_slice(&cleaned);
                    let frame = encode_frame(&msg);
                    let mut w = writer.lock().await;
                    let _ = w.write_all(&frame).await;
                }
            }
        } else {
            let mut msg = Vec::with_capacity(1 + cleaned.len());
            msg.push(WS_MSG_BUFFER_REPLAY);
            msg.extend_from_slice(&cleaned);
            let frame = encode_frame(&msg);
            let mut w = writer.lock().await;
            let _ = w.write_all(&frame).await;
        }
    }

    // Send SYNC
    {
        let s = state.read().await;
        let total = s.output_buffer.total_written;
        let mut sync_msg = vec![WS_MSG_SYNC; 9];
        sync_msg[0] = WS_MSG_SYNC;
        sync_msg[1..9].copy_from_slice(&total.to_be_bytes());
        let frame = encode_frame(&sync_msg);
        let mut w = writer.lock().await;
        let _ = w.write_all(&frame).await;

        // Send current title
        if let Some(ref title) = s.title {
            let mut title_msg = vec![WS_MSG_TITLE];
            title_msg.extend_from_slice(title.as_bytes());
            let frame = encode_frame(&title_msg);
            let _ = w.write_all(&frame).await;
        }

        // Send current activity state
        let state_byte = if s.session_active { 0x01 } else { 0x00 };
        let state_msg = vec![WS_MSG_SESSION_STATE, state_byte];
        let frame = encode_frame(&state_msg);
        let _ = w.write_all(&frame).await;
    }
}

async fn process_client_message(msg_type: u8, data: &[u8], control: &ClientControl) {
    match msg_type {
        WS_MSG_DATA => {
            if counts_as_input(data) {
                control.last_input_at.store(now_millis(), Ordering::Relaxed);
            }
            let _ = control.input_tx.send(data.to_vec()).await;
        }
        WS_MSG_RESIZE => {
            if data.len() >= 4 {
                let new_cols = u16::from_be_bytes([data[0], data[1]]);
                let new_rows = u16::from_be_bytes([data[2], data[3]]);
                let _ = control.resize_tx.send((new_cols, new_rows)).await;
            }
        }
        WS_MSG_DETACH => {
            let _ = control.detach_tx.send(()).await;
        }
        WS_MSG_CLEAR_SCROLLBACK => {
            let _ = control.clear_tx.send(()).await;
        }
        WS_MSG_SET_TITLE => {
            let title = String::from_utf8_lossy(data).trim().to_string();
            let _ = control.title_tx.send(title).await;
        }
        WS_MSG_SIGNAL => {
            if let Some(&sig) = data.first() {
                let _ = control.signal_tx.send(sig as i32).await;
            }
        }
        WS_MSG_SET_META => {
            let _ = control.meta_tx.send(data.to_vec()).await;
        }
        _ => {
            // Ignore other message types (RESUME handled separately)
        }
    }
}

// ── Utility functions ───────────────────────────────────────────────

/// A process's argv, or None when it cannot be read (gone, or not ours).
fn process_argv(pid: i32) -> Option<Vec<String>> {
    #[cfg(target_os = "macos")]
    {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size: libc::size_t = 0;
        let rc = unsafe {
            libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0)
        };
        if rc != 0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size];
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr() as *mut libc::c_void,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(size);
        parse_procargs2(&buf)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let raw = fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
        if raw.is_empty() {
            return None;
        }
        let trimmed = raw.strip_suffix(&[0]).unwrap_or(&raw);
        Some(trimmed.split(|&b| b == 0).map(|w| String::from_utf8_lossy(w).into_owned()).collect())
    }
}

/// Parse a `KERN_PROCARGS2` buffer: argc (native i32), the executable path,
/// NUL padding, then argc NUL-terminated words.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_procargs2(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.len() < 4 {
        return None;
    }
    let argc = i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if argc <= 0 {
        return None;
    }
    let mut i = 4;
    while i < bytes.len() && bytes[i] != 0 {
        i += 1;
    }
    while i < bytes.len() && bytes[i] == 0 {
        i += 1;
    }
    let mut out = Vec::new();
    while (out.len() as i32) < argc && i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i] != 0 {
            i += 1;
        }
        out.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
        i += 1;
    }
    if out.len() as i32 == argc { Some(out) } else { None }
}

/// Whether client DATA is a keystroke for `lastInputAt`. Terminals send some
/// sequences on their own: focus reports (CSI I / CSI O), SGR mouse reports
/// (CSI < ... M/m), replies to the program's queries (DA1/DA2 `CSI ? ... c`,
/// `CSI > ... c`, DECRPM `CSI ? ... $ y`, kitty flags `CSI ? ... u`, cursor
/// position `CSI row ; col R` and `CSI ? row ; col R`, window size
/// `CSI 4/6/8 ; h ; w t`, XTVERSION `DCS > | ... ST`), X10 mouse reports
/// (`CSI M` + 3 bytes) and OSC replies (colors). Counting those would make
/// attaching a browser, or glancing at a window, look like typing a draft.
///
/// `CSI 1 ; <mod> R` with a modifier of 2..=16 is also how xterm sends a
/// modified F3 (Shift+F3 is `CSI 1;2R`), so that one shape still counts as a
/// keystroke: a missed draft gets a message glued onto it, while a false one
/// only delays the message. Unmodified F3 is `SS3 R` and never collides.
fn counts_as_input(data: &[u8]) -> bool {
    let mut i = 0;
    while i < data.len() {
        match terminal_report_len(&data[i..]) {
            Some(n) => i += n,
            None => return true,
        }
    }
    false
}

/// Length of the terminal-generated sequence at the start of `s`, or None
/// when it starts with anything a person could have typed.
fn terminal_report_len(s: &[u8]) -> Option<usize> {
    if s.len() < 3 || s[0] != 0x1b {
        return None;
    }
    if s[1] == b']' {
        // OSC ... BEL or ST
        let mut j = 2;
        while j < s.len() {
            if s[j] == 0x07 {
                return Some(j + 1);
            }
            if s[j] == 0x1b && s.get(j + 1) == Some(&b'\\') {
                return Some(j + 2);
            }
            j += 1;
        }
        return None;
    }
    if s[1] == b'P' {
        // XTVERSION reply: DCS > | name(version) ST
        if s.get(2) != Some(&b'>') || s.get(3) != Some(&b'|') {
            return None;
        }
        let mut j = 4;
        while j + 1 < s.len() {
            if s[j] == 0x1b {
                return if s[j + 1] == b'\\' { Some(j + 2) } else { None };
            }
            j += 1;
        }
        return None;
    }
    if s[1] != b'[' {
        return None;
    }
    if s[2] == b'M' {
        // X10 mouse: CSI M Cb Cx Cy, each byte offset by 32
        return if s.len() >= 6 && s[3..6].iter().all(|&b| b >= 0x20) { Some(6) } else { None };
    }
    let mut j = 2;
    while j < s.len() && (0x30..=0x3f).contains(&s[j]) {
        j += 1;
    }
    let params = &s[2..j];
    let inter_start = j;
    while j < s.len() && (0x20..=0x2f).contains(&s[j]) {
        j += 1;
    }
    let inter = &s[inter_start..j];
    let fin = *s.get(j)?;
    if !(0x40..=0x7e).contains(&fin) {
        return None;
    }
    let lead = params.first().copied();
    let report = match fin {
        b'I' | b'O' => params.is_empty() && inter.is_empty(),
        b'M' | b'm' => lead == Some(b'<'),
        b'c' => lead == Some(b'?') || lead == Some(b'>'),
        b'u' => lead == Some(b'?'),
        b'y' => inter == b"$",
        b'R' => inter.is_empty() && is_cursor_report(params),
        b't' => inter.is_empty() && is_window_size_report(params),
        _ => false,
    };
    if report { Some(j + 1) } else { None }
}

/// `row ; col` (CPR) or `? row ; col [; page]` (DECXCPR) parameters of a
/// `CSI ... R`. `1 ; 2..=16` without `?` is a modified F3, not a report.
fn is_cursor_report(params: &[u8]) -> bool {
    let (decx, body) = match params.first() {
        Some(b'?') => (true, &params[1..]),
        _ => (false, params),
    };
    let nums: Vec<&[u8]> = body.split(|&b| b == b';').collect();
    let all_digits = nums.iter().all(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit));
    if !all_digits {
        return false;
    }
    if decx {
        return nums.len() == 2 || nums.len() == 3;
    }
    if nums.len() != 2 {
        return false;
    }
    let modified_f3 = nums[0] == b"1"
        && std::str::from_utf8(nums[1]).ok().and_then(|m| m.parse::<u32>().ok()).is_some_and(|m| (2..=16).contains(&m));
    !modified_f3
}

/// XTWINOPS replies: `4;h;w` (pixels), `6;h;w` (cell pixels), `8;rows;cols`.
fn is_window_size_report(params: &[u8]) -> bool {
    let nums: Vec<&[u8]> = params.split(|&b| b == b';').collect();
    nums.len() == 3
        && matches!(nums[0], b"4" | b"6" | b"8")
        && nums[1..].iter().all(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
}

/// Apply a SET_META payload: a JSON object whose `parked` key (object or
/// null) and `keep` key (bool) replace the stored values. Other keys are
/// ignored. Returns true when anything changed.
fn apply_meta_patch(meta: &mut SessionMeta, raw: &[u8]) -> bool {
    let Ok(serde_json::Value::Object(patch)) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return false;
    };
    let mut changed = false;
    if let Some(v) = patch.get("parked") {
        let next = match v {
            serde_json::Value::Object(_) => Some(v.clone()),
            serde_json::Value::Null => None,
            _ => meta.parked.clone(),
        };
        if next != meta.parked {
            meta.parked = next;
            changed = true;
        }
    }
    if let Some(serde_json::Value::Bool(k)) = patch.get("keep") {
        if *k != meta.keep {
            meta.keep = *k;
            changed = true;
        }
    }
    changed
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn iso_now() -> String {
    // Simple ISO 8601 format
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();

    // Convert to approximate date/time (good enough for metadata)
    let days = secs / 86400;
    let time_secs = secs % 86400;
    let hours = time_secs / 3600;
    let minutes = (time_secs % 3600) / 60;
    let seconds = time_secs % 60;

    // Simple date calculation from days since epoch
    let (year, month, day) = days_to_date(days as i64);

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, hours, minutes, seconds, millis
    )
}

fn days_to_date(days: i64) -> (i64, u32, u32) {
    // Algorithm from http://howardhinnant.github.io/date_algorithms.html
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Atomic JSON write: write to temp file then rename.
fn atomic_write_json<T: Serialize>(path: &Path, value: &T) {
    let tmp_path = path.with_extension("json.tmp");
    match serde_json::to_string(value) {
        Ok(json) => {
            if fs::write(&tmp_path, &json).is_ok() {
                if fs::rename(&tmp_path, path).is_err() {
                    // Fallback: direct write
                    let _ = fs::write(path, &json);
                }
            } else {
                let _ = fs::write(path, &json);
            }
        }
        Err(_) => {}
    }
}

// ── Unit tests ──────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read as IoRead;
    use std::time::{Duration, Instant};

    // ── OutputBuffer tests ──────────────────────────────────────────

    #[test]
    fn ring_buffer_write_and_read() {
        let mut buf = OutputBuffer::new(64);
        buf.write(b"hello world");
        assert_eq!(buf.read(), b"hello world");
        assert_eq!(buf.size(), 11);
        assert_eq!(buf.total_written, 11.0);
    }

    #[test]
    fn ring_buffer_wraps_around() {
        let mut buf = OutputBuffer::new(16);
        // Write 10 bytes
        buf.write(b"AAAAAAAAAA");
        // Write 10 more -- wraps around the 16-byte buffer
        buf.write(b"BBBBBBBBBB");
        let data = buf.read_raw();
        assert_eq!(data.len(), 16);
        assert_eq!(buf.total_written, 20.0);
        assert!(buf.filled);
        // After wrapping, the most recent 16 bytes should be AAAABBBBBBBBBB
        // Actually: first write puts 10 A's at [0..10], second write puts 10 B's
        // at [10..16] (6 B's) then wraps [0..4] (4 B's).
        // read_raw linearizes from write_pos(4): [4..16] + [0..4]
        // = AAAAAABBBBBB + BBBB = "AAAAAABBBBBBBBBB" -- wait no:
        // buffer state: [B,B,B,B,A,A,A,A,A,A,B,B,B,B,B,B], write_pos=4
        // read_raw: [4..16] + [0..4] = "AAAAAABBBBBB" + "BBBB"
        // = "AAAAAABBBBBBBBBB" which is 16 bytes
        assert_eq!(data.len(), 16);
    }

    #[test]
    fn ring_buffer_read_from_delta() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"first chunk ");
        let offset_after_first = buf.total_written;
        buf.write(b"second chunk");

        let delta = buf.read_from(offset_after_first).unwrap();
        assert_eq!(delta, b"second chunk");
    }

    #[test]
    fn ring_buffer_read_from_fully_caught_up() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"data");
        let delta = buf.read_from(buf.total_written).unwrap();
        assert!(delta.is_empty());
    }

    #[test]
    fn ring_buffer_read_from_overwritten_returns_none() {
        let mut buf = OutputBuffer::new(32);
        buf.write(b"first write that fills buffer!!");
        let early_offset = 5.0;
        // Write enough to push beyond the buffer
        buf.write(b"second write that overwrites everything!!!");
        assert!(buf.read_from(early_offset).is_none());
    }

    // ── RESUME parsing & tail-limited replay ────────────────────────

    #[test]
    fn parse_resume_legacy_8_byte() {
        let data = 1234.5f64.to_be_bytes();
        let (offset, max) = parse_resume(&data).unwrap();
        assert_eq!(offset, 1234.5);
        assert_eq!(max, 0.0); // no limit — full-replay behavior unchanged
    }

    #[test]
    fn parse_resume_16_byte_with_limit() {
        let mut data = Vec::new();
        data.extend_from_slice(&0.0f64.to_be_bytes());
        data.extend_from_slice(&(256.0 * 1024.0f64).to_be_bytes());
        let (offset, max) = parse_resume(&data).unwrap();
        assert_eq!(offset, 0.0);
        assert_eq!(max, 262144.0);
    }

    #[test]
    fn parse_resume_malformed_returns_none() {
        assert!(parse_resume(&[]).is_none());
        assert!(parse_resume(&[0u8; 7]).is_none());
    }

    #[test]
    fn clamp_replay_tail_no_limit_returns_all() {
        let data = b"line one\nline two\n";
        assert_eq!(clamp_replay_tail(data, 0.0), data);
        assert_eq!(clamp_replay_tail(data, -1.0), data);
    }

    #[test]
    fn clamp_replay_tail_within_limit_returns_all() {
        let data = b"short\n";
        assert_eq!(clamp_replay_tail(data, 1024.0), data);
        assert_eq!(clamp_replay_tail(data, data.len() as f64), data);
    }

    #[test]
    fn clamp_replay_tail_clamps_and_starts_after_newline() {
        // 3 lines of 10 bytes each; limit 25 slices mid-line-1,
        // then skips to the start of line 2.
        let data = b"aaaaaaaaa\nbbbbbbbbb\nccccccccc\n";
        let tail = clamp_replay_tail(data, 25.0);
        assert_eq!(tail, b"bbbbbbbbb\nccccccccc\n");
        assert!(tail.len() <= 25);
    }

    #[test]
    fn clamp_replay_tail_no_newline_sends_slice_as_is() {
        let data = vec![b'x'; 100];
        let tail = clamp_replay_tail(&data, 40.0);
        assert_eq!(tail.len(), 40);
        assert!(tail.iter().all(|&b| b == b'x'));
    }

    #[test]
    fn clamp_replay_tail_delta_contract_note() {
        // Delta replay never goes through clamp_replay_tail (see handle_resume) —
        // this documents that read_from output is used verbatim.
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"first chunk ");
        let offset = buf.total_written;
        buf.write(b"second chunk");
        let delta = buf.read_from(offset).unwrap();
        assert_eq!(delta, b"second chunk"); // full delta, no truncation
    }

    #[test]
    fn ring_buffer_capacity_enforcement() {
        let mut buf = OutputBuffer::new(64);
        // Write more than capacity in one shot
        let big = vec![b'X'; 128];
        buf.write(&big);
        assert_eq!(buf.size(), 64);
        assert_eq!(buf.total_written, 128.0);
        // Should contain the last 64 bytes
        let data = buf.read_raw();
        assert_eq!(data.len(), 64);
        assert!(data.iter().all(|&b| b == b'X'));
    }

    #[test]
    fn ring_buffer_empty_read() {
        let buf = OutputBuffer::new(64);
        assert!(buf.read().is_empty());
        assert_eq!(buf.size(), 0);
        assert_eq!(buf.total_written, 0.0);
    }

    #[test]
    fn ring_buffer_exact_capacity_write() {
        let mut buf = OutputBuffer::new(8);
        buf.write(b"12345678");
        assert_eq!(buf.read_raw(), b"12345678");
        assert_eq!(buf.size(), 8);
    }

    // ── sanitize_start tests ────────────────────────────────────────

    #[test]
    fn sanitize_start_skips_to_first_newline() {
        let data = b"partial\nreal line\n".to_vec();
        let result = sanitize_start(data);
        assert_eq!(result, b"real line\n");
    }

    #[test]
    fn sanitize_start_preserves_leading_newline() {
        let data = b"\nfull line\n".to_vec();
        let result = sanitize_start(data);
        assert_eq!(result, b"\nfull line\n");
    }

    #[test]
    fn sanitize_start_no_newline() {
        let data = b"no newline at all".to_vec();
        let result = sanitize_start(data);
        assert_eq!(result, b"no newline at all");
    }

    // ── strip_terminal_queries tests ────────────────────────────────

    #[test]
    fn strip_dsr_sequence() {
        // ESC[6n = DSR (cursor position report request)
        let input = b"before\x1b[6nafter";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"beforeafter");
    }

    #[test]
    fn strip_da1_sequence() {
        // ESC[c = DA1 (device attributes primary)
        let input = b"before\x1b[cafter";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"beforeafter");
    }

    #[test]
    fn strip_da2_sequence() {
        // ESC[>c = DA2 (device attributes secondary)
        let input = b"before\x1b[>cafter";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"beforeafter");
    }

    #[test]
    fn strip_da3_sequence() {
        // ESC[=c = DA3 (device attributes tertiary)
        let input = b"before\x1b[=cafter";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"beforeafter");
    }

    #[test]
    fn strip_dsr_with_question_mark() {
        // ESC[?6n = DSR variant
        let input = b"before\x1b[?6nafter";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"beforeafter");
    }

    #[test]
    fn strip_da1_zero_param() {
        // ESC[0c = DA1 with explicit 0 parameter
        let input = b"before\x1b[0cafter";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"beforeafter");
    }

    #[test]
    fn strip_preserves_non_query_csi() {
        // ESC[1m = SGR bold — must NOT be stripped
        let input = b"before\x1b[1mafter";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"before\x1b[1mafter");
    }

    #[test]
    fn strip_preserves_cursor_movement() {
        // ESC[H = cursor home — must NOT be stripped
        let input = b"\x1b[H\x1b[2J";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"\x1b[H\x1b[2J");
    }

    #[test]
    fn strip_multiple_queries() {
        let input = b"start\x1b[6n\x1b[cmiddle\x1b[>c\x1b[=cend";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"startmiddleend");
    }

    #[test]
    fn strip_empty_input() {
        let result = strip_terminal_queries(b"");
        assert!(result.is_empty());
    }

    #[test]
    fn strip_no_queries_returns_same() {
        let input = b"plain text with no escapes";
        let result = strip_terminal_queries(input);
        assert_eq!(result, input.to_vec());
    }

    #[test]
    fn strip_incomplete_escape_at_end() {
        // ESC at end of buffer — should be preserved, not panic
        let input = b"text\x1b";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"text\x1b");
    }

    #[test]
    fn strip_incomplete_csi_at_end() {
        // ESC[ at end of buffer — should be preserved
        let input = b"text\x1b[";
        let result = strip_terminal_queries(input);
        assert_eq!(result, b"text\x1b[");
    }

    // ── OSC parsing tests ───────────────────────────────────────────

    #[test]
    fn osc_title_osc0_bel() {
        // ESC ] 0 ; title BEL
        let input = b"\x1b]0;my-title\x07rest of data";
        let title = parse_osc_title(input);
        assert_eq!(title.unwrap(), "my-title");
    }

    #[test]
    fn osc_title_osc2_st() {
        // ESC ] 2 ; title ESC\
        let input = b"\x1b]2;another title\x1b\\rest";
        let title = parse_osc_title(input);
        assert_eq!(title.unwrap(), "another title");
    }

    #[test]
    fn osc_title_embedded_in_data() {
        let input = b"some output\x1b]0;new-title\x07more output";
        let title = parse_osc_title(input);
        assert_eq!(title.unwrap(), "new-title");
    }

    #[test]
    fn osc_title_not_found() {
        let input = b"plain text with no OSC";
        assert!(parse_osc_title(input).is_none());
    }

    #[test]
    fn osc_title_non_title_osc() {
        // OSC 7 (cwd notification) — should NOT extract title
        let input = b"\x1b]7;file:///tmp\x07";
        assert!(parse_osc_title(input).is_none());
    }

    #[test]
    fn osc9_notification_bel() {
        // ESC ] 9 ; message BEL
        let input = b"before\x1b]9;hello notification\x07after";
        let (cleaned, notifs) = extract_osc9_notifications(input);
        assert_eq!(notifs.len(), 1);
        assert_eq!(notifs[0], "hello notification");
        assert_eq!(cleaned, b"beforeafter");
    }

    #[test]
    fn osc9_notification_st() {
        // ESC ] 9 ; message ESC\
        let input = b"before\x1b]9;notify me\x1b\\after";
        let (cleaned, notifs) = extract_osc9_notifications(input);
        assert_eq!(notifs.len(), 1);
        assert_eq!(notifs[0], "notify me");
        assert_eq!(cleaned, b"beforeafter");
    }

    #[test]
    fn osc9_multiple_notifications() {
        let input = b"\x1b]9;first\x07middle\x1b]9;second\x07end";
        let (cleaned, notifs) = extract_osc9_notifications(input);
        assert_eq!(notifs.len(), 2);
        assert_eq!(notifs[0], "first");
        assert_eq!(notifs[1], "second");
        assert_eq!(cleaned, b"middleend");
    }

    #[test]
    fn osc9_no_notifications() {
        let input = b"plain text";
        let (cleaned, notifs) = extract_osc9_notifications(input);
        assert!(notifs.is_empty());
        assert_eq!(cleaned, b"plain text");
    }

    #[test]
    fn osc9_partial_sequence_preserved() {
        // Incomplete OSC 9 (no terminator) — should be preserved in output
        let input = b"data\x1b]9;unterminated";
        let (cleaned, notifs) = extract_osc9_notifications(input);
        assert!(notifs.is_empty());
        assert_eq!(cleaned, b"data\x1b]9;unterminated");
    }

    // ── OSC 7 CWD parsing tests ───────────────────────────────────

    #[test]
    fn osc7_basic_path_bel() {
        // ESC ] 7 ; file:///home/user BEL
        let input = b"\x1b]7;file:///home/user\x07";
        let cwd = parse_osc7_cwd(input);
        assert_eq!(cwd.unwrap(), "/home/user");
    }

    #[test]
    fn osc7_basic_path_st() {
        // ESC ] 7 ; file:///tmp ESC\
        let input = b"\x1b]7;file:///tmp\x1b\\";
        let cwd = parse_osc7_cwd(input);
        assert_eq!(cwd.unwrap(), "/tmp");
    }

    #[test]
    fn osc7_with_hostname() {
        // ESC ] 7 ; file://myhost/home/user BEL
        let input = b"\x1b]7;file://myhost/home/user\x07";
        let cwd = parse_osc7_cwd(input);
        assert_eq!(cwd.unwrap(), "/home/user");
    }

    #[test]
    fn osc7_percent_encoded_spaces() {
        // file:///home/my%20folder
        let input = b"\x1b]7;file:///home/my%20folder\x07";
        let cwd = parse_osc7_cwd(input);
        assert_eq!(cwd.unwrap(), "/home/my folder");
    }

    #[test]
    fn osc7_percent_encoded_unicode() {
        // file:///home/caf%C3%A9
        let input = b"\x1b]7;file:///home/caf%C3%A9\x07";
        let cwd = parse_osc7_cwd(input);
        assert_eq!(cwd.unwrap(), "/home/caf\u{e9}");
    }

    #[test]
    fn osc7_embedded_in_data() {
        let input = b"prompt\x1b]7;file:///usr/local\x07$ ls";
        let cwd = parse_osc7_cwd(input);
        assert_eq!(cwd.unwrap(), "/usr/local");
    }

    #[test]
    fn osc7_not_found() {
        let input = b"plain text with no OSC";
        assert!(parse_osc7_cwd(input).is_none());
    }

    #[test]
    fn osc7_not_file_url() {
        // Non-file:// URL should return None
        let input = b"\x1b]7;http:///tmp\x07";
        assert!(parse_osc7_cwd(input).is_none());
    }

    #[test]
    fn percent_decode_basic() {
        assert_eq!(percent_decode("/hello%20world"), "/hello world");
        assert_eq!(percent_decode("/no%2Fslash"), "/no/slash");
        assert_eq!(percent_decode("/plain"), "/plain");
        assert_eq!(percent_decode("%2F"), "/");
    }

    #[test]
    fn percent_decode_invalid_hex() {
        // Invalid percent sequences should be preserved as-is
        assert_eq!(percent_decode("100%ZZ"), "100%ZZ");
        assert_eq!(percent_decode("trailing%"), "trailing%");
        assert_eq!(percent_decode("short%2"), "short%2");
    }

    // ── OSC 1337 inline image tests ─────────────────────────────────

    #[test]
    fn osc1337_basic_inline_image_bel() {
        // Minimal inline image: ESC ] 1337 ; File=inline=1 : <base64> BEL
        // base64 of "PNG" = "UE5H"
        let input = b"before\x1b]1337;File=inline=1:UE5H\x07after";
        let (cleaned, images) = extract_osc1337_images(input);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, b"PNG");
        // Cleaned should have before, placeholder, and after
        let cleaned_str = String::from_utf8_lossy(&cleaned);
        assert!(cleaned_str.starts_with("before"));
        assert!(cleaned_str.contains("[image:"));
        assert!(cleaned_str.ends_with("after"));
    }

    #[test]
    fn osc1337_inline_image_st() {
        // Using ESC\ terminator
        let input = b"\x1b]1337;File=inline=1:UE5H\x1b\\";
        let (_, images) = extract_osc1337_images(input);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, b"PNG");
    }

    #[test]
    fn osc1337_not_inline_stripped() {
        // Non-inline image (inline=0 or absent) — should NOT be extracted
        let input = b"\x1b]1337;File=name=test.png:UE5H\x07";
        let (cleaned, images) = extract_osc1337_images(input);
        assert!(images.is_empty());
        // Non-inline sequence is preserved in output (passed through)
        assert_eq!(cleaned, input.to_vec());
    }

    #[test]
    fn osc1337_with_name_and_size() {
        let input = b"\x1b]1337;File=name=chart.png;size=100;inline=1:UE5H\x07";
        let (_, images) = extract_osc1337_images(input);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, b"PNG");
    }

    #[test]
    fn osc1337_no_match() {
        let input = b"just plain text";
        let (cleaned, images) = extract_osc1337_images(input);
        assert!(images.is_empty());
        assert_eq!(cleaned, input.to_vec());
    }

    #[test]
    fn osc1337_incomplete_preserved() {
        // Incomplete OSC 1337 (no terminator) — should be preserved
        let input = b"\x1b]1337;File=inline=1:UE5H";
        let (cleaned, images) = extract_osc1337_images(input);
        assert!(images.is_empty());
        assert_eq!(cleaned, input.to_vec());
    }

    #[test]
    fn osc1337_unique_ids() {
        let input1 = b"\x1b]1337;File=inline=1:UE5H\x07";
        let input2 = b"\x1b]1337;File=inline=1:UE5H\x07";
        let (_, imgs1) = extract_osc1337_images(input1);
        let (_, imgs2) = extract_osc1337_images(input2);
        assert_ne!(imgs1[0].id, imgs2[0].id);
    }

    #[test]
    fn osc1337_mime_detection() {
        // PNG magic bytes (first 8 bytes of a real PNG)
        let png_header: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        assert_eq!(infer_mime(&png_header), "image/png");

        // JPEG magic bytes
        let jpg_header: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0];
        assert_eq!(infer_mime(&jpg_header), "image/jpeg");

        // GIF magic bytes
        assert_eq!(infer_mime(b"GIF89a"), "image/gif");
    }

    // ── OscExtractor stateful tests ─────────────────────────────────

    #[test]
    fn osc_extractor_single_chunk() {
        // Complete OSC 9 in one chunk works the same as before
        let mut ext = OscExtractor::new();
        let result = ext.feed(b"before\x1b]9;hello\x07after");
        assert_eq!(result.notifications.len(), 1);
        assert_eq!(result.notifications[0], "hello");
        assert_eq!(result.cleaned, b"beforeafter");
    }

    #[test]
    fn osc_extractor_split_osc9() {
        // OSC 9 notification split across two reads
        let mut ext = OscExtractor::new();

        // First read: starts the OSC but no terminator
        let r1 = ext.feed(b"before\x1b]9;hel");
        assert!(r1.notifications.is_empty());
        assert_eq!(r1.cleaned, b"before"); // partial OSC buffered

        // Second read: completes the OSC
        let r2 = ext.feed(b"lo\x07after");
        assert_eq!(r2.notifications.len(), 1);
        assert_eq!(r2.notifications[0], "hello");
        assert_eq!(r2.cleaned, b"after");
    }

    #[test]
    fn osc_extractor_split_osc52() {
        // OSC 52 clipboard split across two reads
        let mut ext = OscExtractor::new();

        // "hello" base64 = "aGVsbG8="
        let r1 = ext.feed(b"data\x1b]52;c;aGVs");
        assert!(r1.clipboard_texts.is_empty());
        assert_eq!(r1.cleaned, b"data");

        let r2 = ext.feed(b"bG8=\x07more");
        assert_eq!(r2.clipboard_texts.len(), 1);
        assert_eq!(r2.clipboard_texts[0], "hello");
        assert_eq!(r2.cleaned, b"more");
    }

    #[test]
    fn osc_extractor_split_osc1337() {
        // OSC 1337 image split across two reads
        let mut ext = OscExtractor::new();

        // "PNG" base64 = "UE5H"
        let r1 = ext.feed(b"text\x1b]1337;File=inline=1:UE");
        assert!(r1.inline_images.is_empty());
        assert_eq!(r1.cleaned, b"text");

        let r2 = ext.feed(b"5H\x07rest");
        assert_eq!(r2.inline_images.len(), 1);
        assert_eq!(r2.inline_images[0].data, b"PNG");
        let cleaned_str = String::from_utf8_lossy(&r2.cleaned);
        assert!(cleaned_str.contains("[image:"));
        assert!(cleaned_str.ends_with("rest"));
    }

    #[test]
    fn osc_extractor_no_partial() {
        // Plain data with no OSC sequences
        let mut ext = OscExtractor::new();
        let r = ext.feed(b"just plain text");
        assert!(r.notifications.is_empty());
        assert!(r.clipboard_texts.is_empty());
        assert!(r.inline_images.is_empty());
        assert_eq!(r.cleaned, b"just plain text");
    }

    #[test]
    fn osc_extractor_esc_at_end() {
        // Lone ESC at end of data — passed through (not buffered).
        // xterm.js handles split escape sequences across write() calls.
        let mut ext = OscExtractor::new();
        let r1 = ext.feed(b"data\x1b");
        assert_eq!(r1.cleaned, b"data\x1b");

        // Next read is independent — no pending ESC to prepend
        let r2 = ext.feed(b"[32mgreen");
        assert_eq!(r2.cleaned, b"[32mgreen");
    }

    #[test]
    fn osc_extractor_complete_then_partial() {
        // One complete OSC followed by a partial in the same chunk
        let mut ext = OscExtractor::new();
        let r1 = ext.feed(b"\x1b]9;first\x07mid\x1b]9;sec");
        assert_eq!(r1.notifications.len(), 1);
        assert_eq!(r1.notifications[0], "first");
        assert_eq!(r1.cleaned, b"mid");

        let r2 = ext.feed(b"ond\x07end");
        assert_eq!(r2.notifications.len(), 1);
        assert_eq!(r2.notifications[0], "second");
        assert_eq!(r2.cleaned, b"end");
    }

    #[test]
    fn osc_extractor_three_way_split() {
        // OSC split across three reads. Since lone ESC is no longer
        // buffered, the ESC flows through in r1. The `]9;hel` in r2
        // starts a new partial OSC (ESC ] from pending would have joined
        // it in the old behavior). Now r2 passes through as-is and r3
        // completes independently.
        let mut ext = OscExtractor::new();
        let r1 = ext.feed(b"a\x1b");
        assert_eq!(r1.cleaned, b"a\x1b");

        // Without the buffered ESC, `]9;hel` is not recognized as OSC start
        let r2 = ext.feed(b"]9;hel");
        assert_eq!(r2.cleaned, b"]9;hel");

        let r3 = ext.feed(b"lo\x07b");
        assert_eq!(r3.cleaned, b"lo\x07b");
    }

    #[test]
    fn find_trailing_partial_osc_complete() {
        // Complete OSC — no partial
        assert!(find_trailing_partial_osc(b"before\x1b]9;msg\x07after").is_none());
    }

    #[test]
    fn find_trailing_partial_osc_incomplete() {
        // Partial OSC at end
        assert_eq!(find_trailing_partial_osc(b"before\x1b]9;msg"), Some(6));
    }

    #[test]
    fn find_trailing_partial_osc_lone_esc() {
        // Lone ESC at end — no longer buffered (passed through)
        assert_eq!(find_trailing_partial_osc(b"data\x1b"), None);
    }

    #[test]
    fn find_trailing_partial_osc_none() {
        // No ESC at all
        assert!(find_trailing_partial_osc(b"plain text").is_none());
    }

    // ── Frame encoding/decoding tests ───────────────────────────────

    #[test]
    fn frame_encode_length_prefix() {
        let payload = b"hello";
        let frame = encode_frame(payload);
        assert_eq!(frame.len(), 4 + 5);
        // Length prefix = 5 in big-endian
        assert_eq!(&frame[0..4], &[0, 0, 0, 5]);
        assert_eq!(&frame[4..], b"hello");
    }

    #[test]
    fn frame_encode_empty_payload() {
        let frame = encode_frame(b"");
        assert_eq!(frame.len(), 4);
        assert_eq!(&frame[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn frame_round_trip() {
        let original = b"test payload with various \x00\x01\x02 bytes";
        let frame = encode_frame(original);

        // Decode: read 4-byte length, then payload
        let len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        let decoded = &frame[4..4 + len];
        assert_eq!(decoded, original);
    }

    #[test]
    fn frame_multiple_in_buffer() {
        let frame1 = encode_frame(b"first");
        let frame2 = encode_frame(b"second");
        let mut combined = Vec::new();
        combined.extend_from_slice(&frame1);
        combined.extend_from_slice(&frame2);

        // Parse first frame
        let len1 = u32::from_be_bytes([combined[0], combined[1], combined[2], combined[3]]) as usize;
        let payload1 = &combined[4..4 + len1];
        assert_eq!(payload1, b"first");

        // Parse second frame
        let offset = 4 + len1;
        let len2 = u32::from_be_bytes([
            combined[offset],
            combined[offset + 1],
            combined[offset + 2],
            combined[offset + 3],
        ]) as usize;
        let payload2 = &combined[offset + 4..offset + 4 + len2];
        assert_eq!(payload2, b"second");
    }

    #[test]
    fn frame_large_payload() {
        let payload = vec![0xAA; 100_000];
        let frame = encode_frame(&payload);
        let len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(len, 100_000);
        assert_eq!(&frame[4..], &payload[..]);
    }

    // ── Gzip compression tests ──────────────────────────────────────

    #[test]
    fn gzip_compress_decompress_round_trip() {
        let original = b"hello world this is a test of gzip compression that should be longer than threshold".to_vec();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut decompressed = Vec::new();
        decoder.read_to_end(&mut decompressed).unwrap();

        assert_eq!(decompressed, original);
    }

    #[test]
    fn gzip_below_threshold_not_compressed() {
        // Data smaller than GZIP_THRESHOLD (4096) — should be sent uncompressed
        let small_data = b"small";
        assert!(small_data.len() < GZIP_THRESHOLD);
        // In the actual code, data < GZIP_THRESHOLD is sent as BUFFER_REPLAY, not GZ
    }

    #[test]
    fn gzip_large_data_round_trip() {
        // Generate repetitive data that compresses well
        let mut original = Vec::with_capacity(8192);
        for _ in 0..8192 {
            original.push(b'A');
        }
        assert!(original.len() >= GZIP_THRESHOLD);

        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        // Compressed should be smaller for repetitive data
        assert!(compressed.len() < original.len());

        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut decompressed = Vec::new();
        decoder.read_to_end(&mut decompressed).unwrap();
        assert_eq!(decompressed, original);
    }

    #[test]
    fn gzip_random_data_may_be_larger() {
        // Random-ish data that doesn't compress well
        let original: Vec<u8> = (0..5000).map(|i| (i * 7 + 13) as u8).collect();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        // The code handles this: if compressed.len() >= original.len(), send uncompressed
        // Just verify the round-trip still works
        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut decompressed = Vec::new();
        decoder.read_to_end(&mut decompressed).unwrap();
        assert_eq!(decompressed, original);
    }

    // ── ThroughputTracker tests ─────────────────────────────────────

    #[test]
    fn throughput_no_samples_returns_zero() {
        let tracker = ThroughputTracker::new();
        assert_eq!(tracker.bps1(), 0.0);
        assert_eq!(tracker.bps5(), 0.0);
        assert_eq!(tracker.bps15(), 0.0);
    }

    #[test]
    fn throughput_single_sample() {
        let mut tracker = ThroughputTracker::new();
        tracker.record(6000); // 6000 bytes
        // bps1 = 6000 / 60 = 100
        let bps = tracker.bps1();
        assert!((bps - 100.0).abs() < 1.0, "expected ~100, got {}", bps);
    }

    #[test]
    fn throughput_windows_independent() {
        let mut tracker = ThroughputTracker::new();
        tracker.record(60000); // 60KB
        // bps1 = 60000/60 = 1000, bps5 = 60000/300 = 200, bps15 = 60000/900 ≈ 66.7
        let b1 = tracker.bps1();
        let b5 = tracker.bps5();
        let b15 = tracker.bps15();
        assert!(b1 > b5, "bps1 ({}) should be > bps5 ({})", b1, b5);
        assert!(b5 > b15, "bps5 ({}) should be > bps15 ({})", b5, b15);
    }

    #[test]
    fn throughput_multiple_samples() {
        let mut tracker = ThroughputTracker::new();
        tracker.record(1000);
        tracker.record(2000);
        tracker.record(3000);
        // Total = 6000, bps1 = 6000/60 = 100
        let bps = tracker.bps1();
        assert!((bps - 100.0).abs() < 1.0);
    }

    #[test]
    fn throughput_prune_old_samples() {
        let mut tracker = ThroughputTracker::new();
        // Manually insert an old sample
        tracker.samples.push(ThroughputSample {
            instant: Instant::now() - Duration::from_secs(20 * 60), // 20 min ago
            bytes: 999_999,
        });
        // Record a new sample
        tracker.record(1000);
        // Old sample should have been pruned
        assert_eq!(tracker.samples.len(), 1);
        assert_eq!(tracker.samples[0].bytes, 1000);
    }

    // ── WS_MSG constants tests ──────────────────────────────────────

    #[test]
    fn ws_msg_constants_match() {
        // Verify constants match the protocol spec
        assert_eq!(WS_MSG_DATA, 0x00);
        assert_eq!(WS_MSG_RESIZE, 0x01);
        assert_eq!(WS_MSG_EXIT, 0x02);
        assert_eq!(WS_MSG_BUFFER_REPLAY, 0x03);
        assert_eq!(WS_MSG_TITLE, 0x04);
        assert_eq!(WS_MSG_NOTIFICATION, 0x05);
        assert_eq!(WS_MSG_RESUME, 0x10);
        assert_eq!(WS_MSG_SYNC, 0x11);
        assert_eq!(WS_MSG_SESSION_STATE, 0x12);
        assert_eq!(WS_MSG_BUFFER_REPLAY_GZ, 0x13);
        assert_eq!(WS_MSG_SESSION_METRICS, 0x14);
        assert_eq!(WS_MSG_IMAGE, 0x17);
        assert_eq!(WS_MSG_CLEAR_SCROLLBACK, 0x23);
        assert_eq!(WS_MSG_SET_TITLE, 0x24);
        assert_eq!(WS_MSG_SIGNAL, 0x25);
        assert_eq!(WS_MSG_OBSERVE, 0x26);
    }

    #[test]
    fn session_meta_title_pinned_only_when_true() {
        let mut meta = test_shared_state().meta;
        assert!(!serde_json::to_string(&meta).unwrap().contains("titlePinned"));
        meta.title_pinned = true;
        assert!(serde_json::to_string(&meta).unwrap().contains("\"titlePinned\":true"));
    }

    // ── SessionMeta serialization tests ─────────────────────────────

    #[test]
    fn session_meta_serializes_camel_case() {
        let meta = SessionMeta {
            id: "abc123".into(),
            command: "bash".into(),
            args: vec![],
            cwd: "/tmp".into(),
            created_at: 1000,
            last_activity: 1000,
            status: "running".into(),
            exit_code: None,
            exited_at: None,
            cols: 80,
            rows: 24,
            pid: 1234,
            started_at: "2026-01-01T00:00:00.000Z".into(),
            total_bytes_written: 0.0,
            last_active_at: "2026-01-01T00:00:00.000Z".into(),
            bytes_per_second: 0.0,
            title: None,
            title_pinned: false,
            error: None,
            bps1: 0.0,
            bps5: 0.0,
            bps15: 0.0,
            foreground_process: None,
            agent_state: AgentState::Idle,
            agent_state_changed_at: 0,
            foreground_pid: None,
            last_input_at: 0,
            parked: None,
            keep: false,
        };
        let json = serde_json::to_string(&meta).unwrap();
        // camelCase fields
        assert!(json.contains("\"createdAt\""));
        assert!(json.contains("\"lastActivity\""));
        assert!(json.contains("\"totalBytesWritten\""));
        assert!(json.contains("\"bytesPerSecond\""));
        // Optional None fields should be absent (skip_serializing_if)
        assert!(!json.contains("\"exitCode\""));
        assert!(!json.contains("\"exitedAt\""));
        assert!(!json.contains("\"title\""));
        assert!(!json.contains("\"error\""));
        assert!(!json.contains("\"foregroundProcess\""));
    }

    #[test]
    fn session_meta_serializes_optional_fields_when_present() {
        let meta = SessionMeta {
            id: "abc123".into(),
            command: "bash".into(),
            args: vec!["-l".into()],
            cwd: "/tmp".into(),
            created_at: 1000,
            last_activity: 2000,
            status: "exited".into(),
            exit_code: Some(0),
            exited_at: Some(3000),
            cols: 120,
            rows: 40,
            pid: 5678,
            started_at: "2026-01-01T00:00:00.000Z".into(),
            total_bytes_written: 1024.0,
            last_active_at: "2026-01-01T00:00:01.000Z".into(),
            bytes_per_second: 512.0,
            title: Some("vim".into()),
            title_pinned: false,
            error: Some("test error".into()),
            bps1: 100.0,
            bps5: 50.0,
            bps15: 25.0,
            foreground_process: None,
            agent_state: AgentState::Idle,
            agent_state_changed_at: 0,
            foreground_pid: None,
            last_input_at: 0,
            parked: None,
            keep: false,
        };
        let json = serde_json::to_string(&meta).unwrap();
        assert!(json.contains("\"exitCode\":0"));
        assert!(json.contains("\"exitedAt\":3000"));
        assert!(json.contains("\"title\":\"vim\""));
        assert!(json.contains("\"error\":\"test error\""));
    }

    #[test]
    fn session_meta_foreground_process_serializes_when_present() {
        let meta = SessionMeta {
            id: "fg01".into(),
            command: "zsh".into(),
            args: vec![],
            cwd: "/tmp".into(),
            created_at: 1000,
            last_activity: 2000,
            status: "running".into(),
            exit_code: None,
            exited_at: None,
            cols: 80,
            rows: 24,
            pid: 1234,
            started_at: "2026-01-01T00:00:00.000Z".into(),
            total_bytes_written: 0.0,
            last_active_at: "2026-01-01T00:00:00.000Z".into(),
            bytes_per_second: 0.0,
            title: None,
            title_pinned: false,
            error: None,
            bps1: 0.0,
            bps5: 0.0,
            bps15: 0.0,
            foreground_process: Some("vim".into()),
            agent_state: AgentState::Idle,
            agent_state_changed_at: 0,
            foreground_pid: None,
            last_input_at: 0,
            parked: None,
            keep: false,
        };
        let json = serde_json::to_string(&meta).unwrap();
        assert!(json.contains("\"foregroundProcess\":\"vim\""));
    }

    #[test]
    fn get_process_name_returns_some_for_current_process() {
        // Our own PID should always be resolvable
        let pid = std::process::id() as libc::pid_t;
        let name = get_process_name(pid);
        assert!(name.is_some(), "should resolve own process name");
        assert!(!name.unwrap().is_empty(), "process name should not be empty");
    }

    #[test]
    fn get_process_name_returns_none_for_invalid_pid() {
        // PID -1 or a very large PID should not resolve
        let name = get_process_name(-1);
        assert!(name.is_none(), "should return None for invalid PID");
    }

    #[test]
    fn get_process_cwd_returns_some_for_current_process() {
        let pid = std::process::id() as libc::pid_t;
        let cwd = get_process_cwd(pid);
        assert!(cwd.is_some(), "should resolve own process CWD");
        let cwd_str = cwd.unwrap();
        assert!(!cwd_str.is_empty(), "CWD should not be empty");
        assert!(cwd_str.starts_with('/'), "CWD should be an absolute path");
    }

    #[test]
    fn get_process_cwd_returns_none_for_invalid_pid() {
        let cwd = get_process_cwd(-1);
        assert!(cwd.is_none(), "should return None for invalid PID");
    }

    // ── days_to_date tests ──────────────────────────────────────────

    #[test]
    fn days_to_date_unix_epoch() {
        let (y, m, d) = days_to_date(0);
        assert_eq!((y, m, d), (1970, 1, 1));
    }

    #[test]
    fn days_to_date_known_date() {
        // 2026-03-01 = days since epoch
        // 2026-03-01 is 20,513 days from epoch
        let (y, m, d) = days_to_date(20_513);
        assert_eq!((y, m, d), (2026, 3, 1));
    }

    // ── Alt-screen detection through EscScanner ────────────────────
    // (scanner and mode-tracking unit tests live in term_modes.rs)

    /// Alt-screen transitions seen while feeding `seq` through one scanner.
    fn alt_events(scanner: &mut EscScanner, seq: &[u8]) -> Vec<AltScreenEvent> {
        seq.iter()
            .filter_map(|&b| scanner.feed(b))
            .filter_map(|e| alt_screen_transition(&e))
            .collect()
    }

    #[test]
    fn scanner_detects_alt_modes() {
        let mut s = EscScanner::new();
        assert_eq!(alt_events(&mut s, b"\x1b[?1049h"), vec![AltScreenEvent::Enter]);
        assert_eq!(alt_events(&mut s, b"\x1b[?1049l"), vec![AltScreenEvent::Exit]);
        assert_eq!(alt_events(&mut s, b"\x1b[?47h"), vec![AltScreenEvent::Enter]);
        assert_eq!(alt_events(&mut s, b"\x1b[?1047l"), vec![AltScreenEvent::Exit]);
        assert_eq!(alt_events(&mut s, b"\x1b[?1049;25h"), vec![AltScreenEvent::Enter]);
    }

    #[test]
    fn scanner_ignores_non_alt_sequences() {
        let mut s = EscScanner::new();
        assert!(alt_events(&mut s, b"\x1b[?25h\x1b[1mhello").is_empty());
        assert!(!s.is_mid_sequence());
    }

    #[test]
    fn scanner_cross_boundary() {
        let mut s = EscScanner::new();
        assert!(alt_events(&mut s, b"\x1b[?10").is_empty());
        assert!(s.is_mid_sequence());
        assert_eq!(alt_events(&mut s, b"49h"), vec![AltScreenEvent::Enter]);
    }

    #[test]
    fn scanner_non_alt_then_alt_and_double_esc() {
        let mut s = EscScanner::new();
        assert_eq!(alt_events(&mut s, b"\x1b[?25h\x1b[?1049h"), vec![AltScreenEvent::Enter]);
        assert_eq!(alt_events(&mut s, b"\x1b\x1b[?1049l"), vec![AltScreenEvent::Exit]);
    }

    // ── Replay preamble ─────────────────────────────────────────────

    #[test]
    fn replay_preamble_restores_modes_lost_to_screen_clear_trim() {
        let mut buf = OutputBuffer::new(4096);
        buf.write(b"$ vim\r\n\x1b[?1049h\x1b[?1h\x1b=\x1b[?2004h\x1b[?1000;1006h\x1b[?25l");
        buf.write(b"\x1b[2J\x1b[HFRAME");
        let body = buf.read();
        let body_text = String::from_utf8_lossy(&body);
        assert!(body_text.starts_with("\x1b[2J"), "trimmed at last clear: {:?}", body_text);
        assert!(!body_text.contains("?2004h"));
        let replay = String::from_utf8(buf.with_replay_preamble(&body)).unwrap();
        assert!(replay.starts_with("\x1b[?1049h"), "re-enters alt screen: {:?}", replay);
        for seq in ["\x1b[?1h", "\x1b[?25l", "\x1b[?1000h", "\x1b[?1006h", "\x1b[?2004h", "\x1b="] {
            assert!(replay.contains(seq), "missing {:?} in {:?}", seq, replay);
        }
        assert!(replay.ends_with("\x1b[2J\x1b[HFRAME"));
    }

    #[test]
    fn replay_preamble_does_not_duplicate_alt_enter_in_body() {
        let mut buf = OutputBuffer::new(4096);
        buf.write(b"prompt\x1b[?1049hALT");
        let body = buf.read();
        let replay = buf.with_replay_preamble(&body);
        let text = String::from_utf8_lossy(&replay);
        assert_eq!(text.matches("?1049h").count(), 1, "{:?}", text);
    }

    #[test]
    fn replay_preamble_empty_for_plain_shell_and_after_exit() {
        let mut buf = OutputBuffer::new(4096);
        buf.write(b"$ ls\r\nfile\r\n");
        assert_eq!(buf.with_replay_preamble(&buf.read()), buf.read());
        buf.write(b"\x1b[?1049h\x1b[?2004h\x1b[?1000hvim\x1b[?1000l\x1b[?2004l\x1b[?1049l$ ");
        let body = buf.read();
        assert_eq!(buf.with_replay_preamble(&body), body);
    }

    #[test]
    fn modes_split_across_writes_are_tracked() {
        let mut buf = OutputBuffer::new(4096);
        buf.write(b"\x1b[?20");
        buf.write(b"04h\x1b[2Jx");
        let replay = String::from_utf8(buf.with_replay_preamble(&buf.read())).unwrap();
        assert!(replay.starts_with("\x1b[?2004h"), "{:?}", replay);
    }

    // ── Dual-buffer OutputBuffer tests ──────────────────────────────

    #[test]
    fn alt_screen_enter_exit_basic() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"normal text");
        buf.write(b"\x1b[?1049h"); // enter alt
        assert!(buf.in_alt_screen);
        buf.write(b"alt content");
        buf.write(b"\x1b[?1049l"); // exit alt
        assert!(!buf.in_alt_screen);
        buf.write(b"back to normal");

        let data = buf.read();
        let text = String::from_utf8_lossy(&data);
        assert!(text.contains("normal text"));
        assert!(text.contains("back to normal"));
        // Alt content is discarded on exit
        assert!(!text.contains("alt content"));
    }

    #[test]
    fn alt_screen_read_includes_alt_content() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"main ");
        buf.write(b"\x1b[?1049h");
        buf.write(b"alt stuff");
        // Still in alt screen — read should include both
        let data = buf.read();
        let text = String::from_utf8_lossy(&data);
        assert!(text.contains("main "));
        assert!(text.contains("alt stuff"));
    }

    #[test]
    fn alt_screen_notify_resize_clears_alt() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"\x1b[?1049h");
        buf.write(b"old redraw content that should be discarded");
        let old_total = buf.total_written;

        buf.notify_resize();

        assert!(buf.alt_buf.is_empty());
        assert_eq!(buf.alt_content_start, old_total);
        assert!(buf.in_alt_screen); // still in alt screen

        buf.write(b"new redraw");
        let data = buf.read();
        let text = String::from_utf8_lossy(&data);
        assert!(!text.contains("old redraw"));
        assert!(text.contains("new redraw"));
    }

    #[test]
    fn alt_screen_notify_resize_noop_when_normal() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"normal text");
        let before = buf.total_written;
        buf.notify_resize();
        assert_eq!(buf.total_written, before);
        assert_eq!(buf.read(), b"normal text");
    }

    #[test]
    fn alt_screen_total_written_monotonic() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"hello"); // 5
        assert_eq!(buf.total_written, 5.0);
        buf.write(b"\x1b[?1049h"); // 8 bytes for the sequence
        let after_enter = buf.total_written;
        assert!(after_enter > 5.0);
        buf.write(b"alt"); // 3
        assert_eq!(buf.total_written, after_enter + 3.0);
        buf.write(b"\x1b[?1049l"); // 8 bytes
        let after_exit = buf.total_written;
        assert!(after_exit > after_enter + 3.0);
    }

    #[test]
    fn alt_screen_read_from_delta_in_alt() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"main stuff");
        let offset = buf.total_written;
        buf.write(b"\x1b[?1049h");
        buf.write(b"alt data");

        let delta = buf.read_from(offset).unwrap();
        let text = String::from_utf8_lossy(&delta);
        // Should include the enter sequence + alt data
        assert!(text.contains("alt data"));
    }

    #[test]
    fn alt_screen_read_from_within_alt() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"\x1b[?1049h");
        buf.write(b"first alt");
        let offset = buf.total_written;
        buf.write(b" second alt");

        let delta = buf.read_from(offset).unwrap();
        assert_eq!(delta, b" second alt");
    }

    #[test]
    fn alt_screen_read_from_caught_up() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"\x1b[?1049h");
        buf.write(b"content");
        let delta = buf.read_from(buf.total_written).unwrap();
        assert!(delta.is_empty());
    }

    #[test]
    fn alt_screen_size_includes_alt() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"main"); // 4
        buf.write(b"\x1b[?1049h"); // 8
        buf.write(b"alt!"); // 4
        // size = main_size(12) + alt_buf.len(4) = 16
        assert_eq!(buf.size(), 16);
    }

    #[test]
    fn alt_screen_size_normal_no_alt() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"just normal");
        assert_eq!(buf.size(), 11);
        assert_eq!(buf.alt_buf.len(), 0);
    }

    #[test]
    fn alt_buffer_cap_enforced() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"\x1b[?1049h");
        // Write more than ALT_BUFFER_CAP
        let big = vec![b'X'; ALT_BUFFER_CAP + 1000];
        buf.write(&big);
        assert!(buf.alt_buf.len() <= ALT_BUFFER_CAP);
    }

    #[test]
    fn alt_screen_multiple_resizes() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"\x1b[?1049h");
        buf.write(b"redraw1");
        buf.notify_resize();
        buf.write(b"redraw2");
        buf.notify_resize();
        buf.write(b"redraw3");

        let data = buf.read();
        let text = String::from_utf8_lossy(&data);
        assert!(!text.contains("redraw1"));
        assert!(!text.contains("redraw2"));
        assert!(text.contains("redraw3"));
    }

    #[test]
    fn alt_screen_enter_exit_enter() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"normal");
        buf.write(b"\x1b[?1049h");
        buf.write(b"alt1");
        buf.write(b"\x1b[?1049l");
        buf.write(b"normal2");
        buf.write(b"\x1b[?1049h");
        buf.write(b"alt2");

        let data = buf.read();
        let text = String::from_utf8_lossy(&data);
        assert!(text.contains("normal"));
        assert!(text.contains("normal2"));
        assert!(!text.contains("alt1")); // discarded on exit
        assert!(text.contains("alt2")); // still in alt screen
    }

    #[test]
    fn alt_screen_cross_write_boundary() {
        // Split the ESC[?1049h sequence across two writes
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"before\x1b[?10");
        assert!(buf.scanner.is_mid_sequence());
        buf.write(b"49hafter");
        assert!(buf.in_alt_screen);
        // "after" should be in alt buffer
        let text = String::from_utf8_lossy(&buf.alt_buf);
        assert_eq!(text, "after");
    }

    #[test]
    fn fast_path_no_esc_bytes() {
        // Plain text with no ESC bytes should take fast path
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"plain text no escapes here");
        assert_eq!(buf.total_written, 26.0);
        assert_eq!(buf.read(), b"plain text no escapes here");
        assert!(!buf.in_alt_screen);
    }

    #[test]
    fn read_truncates_at_screen_clear_normal_mode() {
        let mut buf = OutputBuffer::new(1024);
        // Even in normal mode, read() truncates at last screen clear
        // (this is how Claude Code works — no alt screen, just clearTerminal())
        buf.write(b"before\x1b[2Jafter");
        assert!(!buf.in_alt_screen);
        // read() returns from the last clear onward
        assert_eq!(buf.read(), b"\x1b[2Jafter");
        // raw data is still in the ring buffer (for read_from delta)
        assert_eq!(buf.read_raw(), b"before\x1b[2Jafter");
    }

    #[test]
    fn read_truncates_at_screen_clear_alt_mode() {
        // Alt screen with ED(2) — read() truncates combined output
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"main-content\x1b[?1049h");
        buf.write(b"frame1\x1b[2J\x1b[3J\x1b[Hframe2");
        let replay = buf.read();
        let text = String::from_utf8_lossy(&replay);
        assert!(text.starts_with("\x1b[2J"));
        assert!(text.contains("frame2"));
        assert!(!text.contains("frame1"));
        assert!(!text.contains("main-content"));
    }

    #[test]
    fn read_truncates_at_last_clear_terminal() {
        // Simulates Claude Code (ink) behavior: no alt screen, just
        // clearTerminal() = ESC[2J ESC[3J ESC[H on every render
        let mut buf = OutputBuffer::new(4096);
        buf.write(b"shell prompt stuff\r\n$ claude\r\n");
        // First render: clearTerminal + frame
        buf.write(b"\x1b[2J\x1b[3J\x1b[Hframe1-full-screen-content");
        // Second render
        buf.write(b"\x1b[2J\x1b[3J\x1b[Hframe2-updated-content");
        // Third render
        buf.write(b"\x1b[2J\x1b[3J\x1b[Hframe3-latest");

        let replay = buf.read();
        let text = String::from_utf8_lossy(&replay);
        // Should only contain the last frame (from last ESC[2J onward)
        assert!(text.starts_with("\x1b[2J\x1b[3J\x1b[Hframe3"));
        assert!(!text.contains("frame1"));
        assert!(!text.contains("frame2"));
        assert!(!text.contains("shell prompt"));
    }

    #[test]
    fn read_no_truncation_without_clears() {
        // Plain shell with no screen clears — full replay preserved
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"$ ls\r\nfile1 file2\r\n$ pwd\r\n/home/user\r\n");
        assert_eq!(buf.read(), b"$ ls\r\nfile1 file2\r\n$ pwd\r\n/home/user\r\n");
    }

    #[test]
    fn read_from_delta_not_truncated() {
        // Delta replay (read_from) should NOT truncate — client is live
        let mut buf = OutputBuffer::new(4096);
        buf.write(b"before");
        let offset = buf.total_written;
        buf.write(b"\x1b[2Jafter-clear");
        let delta = buf.read_from(offset).unwrap();
        // Delta includes everything since offset, no truncation
        assert_eq!(delta, b"\x1b[2Jafter-clear");
    }

    #[test]
    fn existing_ring_buffer_unchanged_without_alt() {
        // Verify existing ring buffer behavior is preserved
        let mut buf = OutputBuffer::new(16);
        buf.write(b"AAAAAAAAAA"); // 10
        buf.write(b"BBBBBBBBBB"); // 10 more, wraps
        let data = buf.read_raw();
        assert_eq!(data.len(), 16);
        assert_eq!(buf.total_written, 20.0);
        assert!(buf.filled);
    }

    #[test]
    fn existing_read_from_delta_without_alt() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"first chunk ");
        let offset = buf.total_written;
        buf.write(b"second chunk");
        let delta = buf.read_from(offset).unwrap();
        assert_eq!(delta, b"second chunk");
    }

    #[test]
    fn existing_read_from_overwritten() {
        let mut buf = OutputBuffer::new(32);
        buf.write(b"first write that fills buffer!!");
        let early = 5.0;
        buf.write(b"second write that overwrites everything!!!");
        assert!(buf.read_from(early).is_none());
    }

    // ── SparklineRing tests ──────────────────────────────────────────

    #[test]
    fn sparkline_ring_empty() {
        let ring = SparklineRing::new();
        assert_eq!(ring.len(), 0);
        assert!(ring.to_vec().is_empty());
    }

    #[test]
    fn sparkline_ring_push_and_read() {
        let mut ring = SparklineRing::new();
        ring.push(1.0);
        ring.push(2.0);
        ring.push(3.0);
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.to_vec(), vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn sparkline_ring_wraps_at_capacity() {
        let mut ring = SparklineRing::new();
        for i in 0..SPARKLINE_RING_CAP {
            ring.push(i as f64);
        }
        assert_eq!(ring.len(), SPARKLINE_RING_CAP);
        assert_eq!(ring.to_vec()[0], 0.0);
        assert_eq!(ring.to_vec()[SPARKLINE_RING_CAP - 1], (SPARKLINE_RING_CAP - 1) as f64);

        ring.push(99999.0);
        assert_eq!(ring.len(), SPARKLINE_RING_CAP);
        let v = ring.to_vec();
        assert_eq!(v[0], 1.0);
        assert_eq!(v[SPARKLINE_RING_CAP - 1], 99999.0);
    }

    #[test]
    fn sparkline_ring_encode_decode() {
        let mut ring = SparklineRing::new();
        ring.push(1.5);
        ring.push(2.5);
        ring.push(0.0);

        let encoded = ring.encode();
        assert_eq!(encoded.len(), 2 + 3 * 8);
        let count = u16::from_be_bytes([encoded[0], encoded[1]]);
        assert_eq!(count, 3);

        let v0 = f64::from_be_bytes(encoded[2..10].try_into().unwrap());
        assert_eq!(v0, 1.5);
    }

    // ── OutputBuffer::tail tests ─────────────────────────────────────

    #[test]
    fn tail_unfilled_returns_last_n() {
        let mut buf = OutputBuffer::new(64);
        buf.write(b"hello world");
        assert_eq!(buf.tail(5), b"world");
        assert_eq!(buf.tail(100), b"hello world");
        assert!(OutputBuffer::new(64).tail(10).is_empty());
    }

    #[test]
    fn tail_spans_ring_wrap() {
        let mut buf = OutputBuffer::new(16);
        buf.write(b"0123456789"); // write_pos 10
        buf.write(b"abcdefgh"); // wraps: write_pos 2, filled
        assert_eq!(buf.tail(4), b"efgh");
        assert_eq!(buf.tail(10), b"89abcdefgh");
        assert_eq!(buf.tail(64), b"23456789abcdefgh");
    }

    #[test]
    fn tail_uses_alt_buffer_in_alt_screen() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"main stuff");
        buf.write(b"\x1b[?1049h");
        buf.write(b"alt screen frame");
        assert_eq!(buf.tail(5), b"frame");
        buf.write(b"\x1b[?1049l");
        assert_eq!(buf.tail(1), b"l");
    }

    #[test]
    fn output_buffer_clear_resets_buffer() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"hello world this is some data");
        assert!(buf.total_written > 0.0);
        let tw_before = buf.total_written;

        buf.clear();

        // Buffer contents should be empty
        assert_eq!(buf.read(), Vec::<u8>::new());
        assert_eq!(buf.write_pos, 0);
        assert!(!buf.filled);
        assert!(buf.alt_buf.is_empty());
        assert!(!buf.in_alt_screen);
        // total_written must NOT be reset — clients depend on monotonic offset
        assert_eq!(buf.total_written, tw_before);
    }

    #[test]
    fn output_buffer_clear_while_in_alt_screen() {
        let mut buf = OutputBuffer::new(1024);
        buf.write(b"normal content");
        // Manually enter alt screen state for testing
        buf.write(b"\x1b[?1049h");
        assert!(buf.in_alt_screen);
        buf.write(b"alt content");

        buf.clear();

        assert_eq!(buf.read(), Vec::<u8>::new());
        assert!(!buf.in_alt_screen);
        assert!(buf.alt_buf.is_empty());
    }

    fn test_shared_state() -> SharedState {
        let meta = SessionMeta {
            id: "test1234".into(),
            command: "bash".into(),
            args: vec![],
            cwd: "/tmp".into(),
            created_at: 1000,
            last_activity: 1000,
            status: "running".into(),
            exit_code: None,
            exited_at: None,
            cols: 80,
            rows: 24,
            pid: 1234,
            started_at: "2026-01-01T00:00:00.000Z".into(),
            total_bytes_written: 0.0,
            last_active_at: "2026-01-01T00:00:00.000Z".into(),
            bytes_per_second: 0.0,
            title: None,
            title_pinned: false,
            error: None,
            bps1: 0.0,
            bps5: 0.0,
            bps15: 0.0,
            foreground_process: None,
            agent_state: AgentState::Idle,
            agent_state_changed_at: 0,
            foreground_pid: None,
            last_input_at: 0,
            parked: None,
            keep: false,
        };
        SharedState {
            output_buffer: OutputBuffer::new(1024),
            meta,
            meta_dirty: false,
            session_active: true,
            exit_code: None,
            throughput: ThroughputTracker::new(),
            title: None,
            title_pinned: false,
            last_metrics_nonzero: false,
            sparkline: SparklineRing::new(),
            clients_attached: 0,
        }
    }

    #[test]
    fn clear_scrollback_resets_reported_size_but_keeps_resume_offset() {
        let mut state = test_shared_state();

        // Simulate output: ring buffer grows AND reported size grows in lockstep
        // (mirrors the write path: output_buffer.write + meta.total_bytes_written +=).
        let data = b"hundreds of megabytes of output, pretend this is huge";
        state.output_buffer.write(data);
        state.meta.total_bytes_written += data.len() as f64;

        assert!(state.meta.total_bytes_written > 0.0);
        let resume_offset_before = state.output_buffer.total_written;
        assert!(resume_offset_before > 0.0);

        state.clear_scrollback();

        // Reported output size (drives SESSION_METRICS / UI) must drop to zero.
        assert_eq!(state.meta.total_bytes_written, 0.0);
        // Ring buffer contents are gone.
        assert_eq!(state.output_buffer.read(), Vec::<u8>::new());
        assert_eq!(state.output_buffer.main_size(), 0);
        // RESUME/SYNC offset must stay monotonic — NOT reset — so reconnecting
        // clients with a stale cached offset still reconcile correctly.
        assert_eq!(state.output_buffer.total_written, resume_offset_before);
        // Meta is flagged dirty so the JSON snapshot persists the reset size.
        assert!(state.meta_dirty);
    }

    #[test]
    fn clear_scrollback_then_new_output_resumes_coherently() {
        let mut state = test_shared_state();

        let first = b"old output before clear";
        state.output_buffer.write(first);
        state.meta.total_bytes_written += first.len() as f64;

        state.clear_scrollback();
        let offset_at_clear = state.output_buffer.total_written;

        // New output after the clear.
        let second = b"fresh output after clear";
        state.output_buffer.write(second);
        state.meta.total_bytes_written += second.len() as f64;

        // Reported size reflects only post-clear output.
        assert_eq!(state.meta.total_bytes_written, second.len() as f64);
        // A client that resumes from the clear offset gets exactly the new bytes,
        // and nothing from before the clear (no pre-clear replay).
        let delta = state.output_buffer.read_from(offset_at_clear).unwrap();
        assert_eq!(delta, second);
        // The monotonic offset advanced past the clear point.
        assert_eq!(
            state.output_buffer.total_written,
            offset_at_clear + second.len() as f64
        );
    }

    // ── counts_as_input / SET_META ──────────────────────────────────

    #[test]
    fn counts_as_input_ignores_focus_and_mouse_reports() {
        assert!(!counts_as_input(b""));
        assert!(!counts_as_input(b"\x1b[I"));
        assert!(!counts_as_input(b"\x1b[O\x1b[I"));
        assert!(!counts_as_input(b"\x1b[<0;10;5M\x1b[<0;10;5m"));
        assert!(counts_as_input(b"a"));
        assert!(counts_as_input(b"\x1b[Ia"));
        assert!(counts_as_input(b"\r"));
        assert!(counts_as_input(b"\x1b[A"));
        assert!(counts_as_input(b"\x1b[<garbage"));
        // Replies to the program's own queries are not keystrokes.
        assert!(!counts_as_input(b"\x1b[?62;22c\x1b[>1;10;0c"));
        assert!(!counts_as_input(b"\x1b[?2026;2$y\x1b[?0u"));
        assert!(!counts_as_input(b"\x1b]11;rgb:0000/0000/0000\x07\x1b]10;rgb:ffff/ffff/ffff\x1b\\"));
        assert!(counts_as_input(b"\x1b[1;5D"));
        assert!(counts_as_input(b"\x1b"));
    }

    #[test]
    fn counts_as_input_ignores_xtversion_and_cursor_reports() {
        // XTVERSION, alone and with either terminator form missing
        assert!(!counts_as_input(b"\x1bP>|xterm.js(5.5.0)\x1b\\"));
        assert!(!counts_as_input(b"\x1bP>|MaxPane 1.4\x1b\\"));
        assert!(counts_as_input(b"\x1bP>|unterminated"));
        assert!(counts_as_input(b"\x1bP>|x\x1bq"));
        // Alt+Shift+P is ESC P, and stays a keystroke
        assert!(counts_as_input(b"\x1bP"));
        assert!(counts_as_input(b"\x1bPhello"));
        // Cursor position, plain and DEC-private
        assert!(!counts_as_input(b"\x1b[12;1R"));
        assert!(!counts_as_input(b"\x1b[1;1R"));
        assert!(!counts_as_input(b"\x1b[40;120R"));
        assert!(!counts_as_input(b"\x1b[?12;1R"));
        assert!(!counts_as_input(b"\x1b[?12;1;1R"));
        assert!(!counts_as_input(b"\x1b[?1;5R"));
        // ... back to back with each other and with other reports
        assert!(!counts_as_input(b"\x1bP>|xterm.js(5.5.0)\x1b\\\x1b[12;1R"));
        assert!(!counts_as_input(b"\x1b[12;1R\x1bP>|x\x1b\\\x1b[?62;22c\x1b[I"));
        assert!(!counts_as_input(b"\x1b[?2026;2$y\x1b[3;7R\x1b]11;rgb:0/0/0\x07"));
        // Modified F3 (Shift/Alt/Ctrl+F3 = CSI 1;2..16 R) is a keystroke
        assert!(counts_as_input(b"\x1b[1;2R"));
        assert!(counts_as_input(b"\x1b[1;5R"));
        assert!(counts_as_input(b"\x1b[1;16R"));
        assert!(!counts_as_input(b"\x1b[1;17R"));
        // Malformed or bare R sequences count
        assert!(counts_as_input(b"\x1b[R"));
        assert!(counts_as_input(b"\x1b[5R"));
        assert!(counts_as_input(b"\x1b[;5R"));
        assert!(counts_as_input(b"\x1b[1;2;3R"));
        // Typing after a report still counts
        assert!(counts_as_input(b"\x1b[12;1Rhi"));
        assert!(counts_as_input(b"\x1bP>|x\x1b\\a"));
        // Window size and X10 mouse reports
        assert!(!counts_as_input(b"\x1b[8;24;80t\x1b[4;480;640t\x1b[6;20;10t"));
        assert!(counts_as_input(b"\x1b[8;24t"));
        assert!(!counts_as_input(b"\x1b[M !!\x1b[M#!!"));
        assert!(counts_as_input(b"\x1b[M !"));
        // Real keystrokes still count
        assert!(counts_as_input(b"\x1bOR"));
        assert!(counts_as_input(b"\x1b[13~"));
    }

    fn meta_for_patch() -> SessionMeta {
        let mut meta: SessionMeta = serde_json::from_str(
            r#"{"id":"m1","command":"zsh","args":[],"cwd":"/tmp","createdAt":1,"lastActivity":1,
                "status":"running","cols":80,"rows":24,"pid":1,"startedAt":"","totalBytesWritten":0,
                "lastActiveAt":"","bytesPerSecond":0,"bps1":0,"bps5":0,"bps15":0,
                "agentState":"idle","agentStateChangedAt":0}"#,
        )
        .unwrap();
        meta.keep = false;
        meta
    }

    #[test]
    fn apply_meta_patch_sets_and_clears_parked_and_keep() {
        let mut meta = meta_for_patch();
        assert!(!apply_meta_patch(&mut meta, b"not json"));
        assert!(!apply_meta_patch(&mut meta, b"[1]"));
        assert!(apply_meta_patch(&mut meta, br#"{"parked":{"sessionId":"s"},"keep":true}"#));
        assert_eq!(meta.parked.as_ref().unwrap()["sessionId"], "s");
        assert!(meta.keep);
        // Same values again: no change, so no disk write.
        assert!(!apply_meta_patch(&mut meta, br#"{"keep":true}"#));
        // A non-object, non-null parked is ignored.
        assert!(!apply_meta_patch(&mut meta, br#"{"parked":5}"#));
        assert!(apply_meta_patch(&mut meta, br#"{"parked":null,"keep":false}"#));
        assert!(meta.parked.is_none());
        assert!(!meta.keep);
        let json = serde_json::to_string(&meta).unwrap();
        assert!(!json.contains("parked") && !json.contains("keep") && !json.contains("lastInputAt"));
    }

    #[test]
    fn parse_procargs2_reads_argv_words() {
        let mut buf = 3i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/local/bin/claude\0\0\0claude\0--mcp-config\0/a b.json\0FOO=bar\0");
        assert_eq!(
            parse_procargs2(&buf).unwrap(),
            vec!["claude", "--mcp-config", "/a b.json"]
        );
        assert!(parse_procargs2(&buf[..10]).is_none());
        assert!(parse_procargs2(&0i32.to_ne_bytes()).is_none());
    }

    #[test]
    fn process_argv_reads_own_argv() {
        let argv = process_argv(std::process::id() as i32).expect("own argv");
        assert!(!argv.is_empty());
    }
}
