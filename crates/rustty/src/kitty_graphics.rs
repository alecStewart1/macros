//! Kitty Graphics Protocol (`ESC _ G key=val,...;base64 ESC \`) parser, chunked transfer
//! reassembly, image store, and viewport placement tracking.

use std::collections::HashMap;
use std::sync::Arc;

use crate::base64;

/// Pixel format for Kitty Graphics Protocol images (`f=24`, `f=32`, `f=100`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum KittyImageFormat {
    Rgb24 = 24,
    Rgba32 = 32,
    Png = 100,
}

impl KittyImageFormat {
    pub const fn from_u16(v: u16) -> Option<Self> {
        match v {
            24 => Some(Self::Rgb24),
            32 => Some(Self::Rgba32),
            100 => Some(Self::Png),
            _ => None,
        }
    }
}

/// Decoded image stored by the Kitty Graphics Protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyImage {
    pub id: u32,
    pub format: KittyImageFormat,
    pub pixel_width: usize,
    pub pixel_height: usize,
    pub data: Arc<Vec<u8>>,
    /// Monotonic revision bumped whenever this image id is uploaded/replaced.
    pub revision: u64,
}

/// Active placement of a [`KittyImage`] onto a terminal grid cell position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyImagePlacement {
    pub image_id: u32,
    pub placement_id: u32,
    /// Absolute line index on primary screen (`scrollback.len() + cursor.row`), or
    /// viewport row on alternate screen.
    pub row: usize,
    pub col: usize,
    pub columns: Option<usize>,
    pub rows: Option<usize>,
    pub z_index: i32,
    pub is_alternate_screen: bool,
    /// Primary scrollback eviction count at placement time so scrolled-off placements
    /// stay anchored to their logical line even after the ring buffer wraps.
    pub evicted_base: usize,
}

/// Parsed Kitty Graphics Protocol command (`ESC _ G key=val,...;base64 ESC \`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyGraphicsCommand {
    pub action: char,
    pub format: KittyImageFormat,
    pub image_id: u32,
    pub placement_id: u32,
    pub pixel_width: usize,
    pub pixel_height: usize,
    pub columns: Option<usize>,
    pub rows: Option<usize>,
    pub z_index: i32,
    /// `0` = respond, `1` = suppress OK, `2` = suppress all.
    pub quiet: u8,
    pub more_chunks: bool,
    pub delete_target: Option<char>,
    /// Raw base64 payload (decoded after chunked `m=1..0` reassembly).
    pub base64_payload: String,
}

impl KittyGraphicsCommand {
    /// Parses an APC payload starting with `'G'` (`0x47`). Returns `None` if not a Kitty graphics
    /// command.
    pub fn parse(apc_payload: &[u8]) -> Option<Self> {
        if apc_payload.first() != Some(&b'G') {
            return None;
        }
        let rest = &apc_payload[1..];
        let (header_bytes, body_bytes) = match rest.iter().position(|&b| b == b';') {
            Some(pos) => (&rest[..pos], &rest[pos + 1..]),
            None => (rest, &[][..]),
        };

        let header = String::from_utf8_lossy(header_bytes);
        let mut action = 't';
        let mut format = KittyImageFormat::Rgba32;
        let mut image_id = 0u32;
        let mut placement_id = 0u32;
        let mut pixel_width = 0usize;
        let mut pixel_height = 0usize;
        let mut columns = None;
        let mut rows = None;
        let mut z_index = 0i32;
        let mut quiet = 0u8;
        let mut more_chunks = false;
        let mut delete_target = None;

        if !header.is_empty() {
            for pair in header.split(',') {
                let Some((key, val)) = pair.split_once('=') else {
                    continue;
                };
                match key {
                    "a" => {
                        if let Some(ch) = val.chars().next() {
                            action = ch;
                        }
                    }
                    "f" => {
                        if let Ok(n) = val.parse::<u16>()
                            && let Some(fmt) = KittyImageFormat::from_u16(n)
                        {
                            format = fmt;
                        }
                    }
                    "i" => {
                        if let Ok(n) = val.parse::<u32>() {
                            image_id = n;
                        }
                    }
                    "p" => {
                        if let Ok(n) = val.parse::<u32>() {
                            placement_id = n;
                        }
                    }
                    "s" => {
                        if let Ok(n) = val.parse::<usize>() {
                            pixel_width = n;
                        }
                    }
                    "v" => {
                        if let Ok(n) = val.parse::<usize>() {
                            pixel_height = n;
                        }
                    }
                    "c" => columns = val.parse::<usize>().ok(),
                    "r" => rows = val.parse::<usize>().ok(),
                    "z" => {
                        if let Ok(n) = val.parse::<i32>() {
                            z_index = n;
                        }
                    }
                    "q" => {
                        if let Ok(n) = val.parse::<u8>() {
                            quiet = n;
                        }
                    }
                    "m" => more_chunks = val == "1",
                    "d" => delete_target = val.chars().next(),
                    _ => {}
                }
            }
        }

        let base64_payload = if body_bytes.is_empty() {
            String::new()
        } else {
            String::from_utf8_lossy(body_bytes).into_owned()
        };

        Some(Self {
            action,
            format,
            image_id,
            placement_id,
            pixel_width,
            pixel_height,
            columns,
            rows,
            z_index,
            quiet,
            more_chunks,
            delete_target,
            base64_payload,
        })
    }
}

/// Manages chunked Kitty Graphics Protocol uploads, decoded images, and active viewport placements.
///
/// Every store is bounded: terminal output is attacker-influenced (any program
/// running in the pane, or a remote multiplexer peer's forwarded output), so a
/// runaway client must not be able to exhaust editor memory. See
/// [`MAX_PENDING_BASE64_CHARS`], [`MAX_TOTAL_IMAGE_BYTES`], [`MAX_IMAGES`] and
/// [`MAX_PLACEMENTS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyGraphicsStore {
    pub images: HashMap<u32, KittyImage>,
    pub placements: Vec<KittyImagePlacement>,
    next_auto_id: u32,
    next_revision: u64,
    pending_command: Option<KittyGraphicsCommand>,
    pending_base64: String,
}

/// Cap on the reassembled base64 of one chunked upload (32 MiB ≈ 24 MiB
/// decoded). The VT parser already caps a single APC payload at 16 MiB, so any
/// legitimate image fits; a client dribbling endless `m=1` chunks hits this and
/// the transfer is abandoned instead of growing the buffer forever.
const MAX_PENDING_BASE64_CHARS: usize = 32 << 20;

/// Cap on the sum of decoded image bytes kept in the store (256 MiB). New
/// uploads evict the oldest images (lowest revision) to make room.
const MAX_TOTAL_IMAGE_BYTES: usize = 256 << 20;

/// Cap on stored image ids. Oldest uploads are evicted with the same rule as
/// the byte budget.
const MAX_IMAGES: usize = 64;

/// Cap on active placements. Pushing past the cap drops the oldest placement.
const MAX_PLACEMENTS: usize = 4096;

impl Default for KittyGraphicsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl KittyGraphicsStore {
    pub fn new() -> Self {
        Self {
            images: HashMap::new(),
            placements: Vec::new(),
            next_auto_id: 1,
            next_revision: 1,
            pending_command: None,
            pending_base64: String::new(),
        }
    }

    pub fn clear(&mut self) {
        self.images.clear();
        self.placements.clear();
        self.pending_command = None;
        self.pending_base64.clear();
    }

    /// Processes a Kitty graphics command on the primary screen and returns an optional response.
    pub fn process(
        &mut self,
        cmd: KittyGraphicsCommand,
        cursor_row: usize,
        cursor_col: usize,
    ) -> Option<String> {
        self.process_on_screen(cmd, cursor_row, cursor_col, false, 0)
    }

    /// Insert an image, evicting the oldest uploads (lowest revision) when the
    /// count or byte budget would be exceeded. An individually over-budget
    /// image is dropped instead of inserted (the invariant is local, not
    /// dependent on the parser's payload cap). Evicted images' placements are
    /// dropped with them, so no placement references a missing image. Returns
    /// whether the image was stored.
    fn insert_image_bounded(&mut self, id: u32, image: KittyImage) -> bool {
        if image.data.len() > MAX_TOTAL_IMAGE_BYTES {
            return false;
        }
        self.images.insert(id, image);
        loop {
            let total: usize = self.images.values().map(|i| i.data.len()).sum();
            if self.images.len() <= MAX_IMAGES && total <= MAX_TOTAL_IMAGE_BYTES {
                break;
            }
            // Evict the lowest-revision (oldest) image; the new image is
            // always within budget on its own, so this loop terminates with
            // it still present.
            let oldest = self
                .images
                .values()
                .min_by_key(|i| i.revision)
                .map(|i| i.id)
                .expect("bounded store evicted from an empty store");
            if oldest == id {
                break;
            }
            self.images.remove(&oldest);
            self.placements.retain(|p| p.image_id != oldest);
        }
        true
    }

    /// Push a placement, dropping the oldest one past [`MAX_PLACEMENTS`].
    fn push_placement_bounded(&mut self, placement: KittyImagePlacement) {
        if self.placements.len() >= MAX_PLACEMENTS {
            self.placements.remove(0);
        }
        self.placements.push(placement);
    }

    /// Processes a Kitty graphics command, tagging placements with screen & scrollback anchor.
    pub fn process_on_screen(
        &mut self,
        cmd: KittyGraphicsCommand,
        cursor_row: usize,
        cursor_col: usize,
        is_alternate_screen: bool,
        evicted_base: usize,
    ) -> Option<String> {
        // Chunked transfer reassembly (`m=1` ... `m=0`) before base64 decoding.
        if self.pending_command.is_some() || cmd.more_chunks {
            if self.pending_command.is_none() {
                self.pending_base64 = cmd.base64_payload.clone();
                self.pending_command = Some(cmd.clone());
            } else {
                self.pending_base64.push_str(&cmd.base64_payload);
            }
            if self.pending_base64.len() > MAX_PENDING_BASE64_CHARS {
                // Over-budget transfer: abandon it rather than grow without
                // bound. A later `m=1` simply starts a fresh (capped) transfer.
                self.pending_command = None;
                self.pending_base64.clear();
                return None;
            }
            if cmd.more_chunks {
                return None;
            }
            let base = self.pending_command.take()?;
            let combined = std::mem::take(&mut self.pending_base64);
            let decoded = base64::decode(combined.as_bytes()).unwrap_or_default();
            return self.execute_complete(
                &base,
                decoded,
                cursor_row,
                cursor_col,
                is_alternate_screen,
                evicted_base,
            );
        }

        let decoded = if cmd.base64_payload.is_empty() {
            Vec::new()
        } else {
            base64::decode(cmd.base64_payload.as_bytes()).unwrap_or_default()
        };
        self.execute_complete(
            &cmd,
            decoded,
            cursor_row,
            cursor_col,
            is_alternate_screen,
            evicted_base,
        )
    }

    fn execute_complete(
        &mut self,
        cmd: &KittyGraphicsCommand,
        decoded_payload: Vec<u8>,
        cursor_row: usize,
        cursor_col: usize,
        is_alternate_screen: bool,
        evicted_base: usize,
    ) -> Option<String> {
        match cmd.action {
            'q' => {
                let id = if cmd.image_id != 0 { cmd.image_id } else { 1 };
                (cmd.quiet == 0).then(|| format!("\x1b_Gi={id};OK\x1b\\"))
            }
            't' | 'T' => {
                let assigned_id = if cmd.image_id != 0 {
                    cmd.image_id
                } else {
                    let id = self.next_auto_id;
                    self.next_auto_id = self.next_auto_id.wrapping_add(1).max(1);
                    id
                };
                let rev = self.next_revision;
                self.next_revision = self.next_revision.wrapping_add(1).max(1);
                let stored = self.insert_image_bounded(
                    assigned_id,
                    KittyImage {
                        id: assigned_id,
                        format: cmd.format,
                        pixel_width: cmd.pixel_width,
                        pixel_height: cmd.pixel_height,
                        data: Arc::new(decoded_payload),
                        revision: rev,
                    },
                );
                if cmd.action == 'T' && stored {
                    self.push_placement_bounded(KittyImagePlacement {
                        image_id: assigned_id,
                        placement_id: cmd.placement_id,
                        row: cursor_row,
                        col: cursor_col,
                        columns: cmd.columns,
                        rows: cmd.rows,
                        z_index: cmd.z_index,
                        is_alternate_screen,
                        evicted_base,
                    });
                }
                if cmd.action == 'T' && !stored {
                    // The image was dropped as over-budget; don't answer OK.
                    return (cmd.quiet < 2).then(|| {
                        format!("\x1b_Gi={assigned_id};ERROR:image exceeds the terminal's memory budget\x1b\\")
                    });
                }
                // Per the Kitty Graphics Protocol spec, terminals must not send
                // a response when the client did not supply an explicit image id.
                (cmd.image_id != 0 && cmd.quiet == 0)
                    .then(|| format!("\x1b_Gi={assigned_id};OK\x1b\\"))
            }
            'p' => {
                if !self.images.contains_key(&cmd.image_id) {
                    return (cmd.quiet < 2)
                        .then(|| format!("\x1b_Gi={};ENOENT:image not found\x1b\\", cmd.image_id));
                }
                self.push_placement_bounded(KittyImagePlacement {
                    image_id: cmd.image_id,
                    placement_id: cmd.placement_id,
                    row: cursor_row,
                    col: cursor_col,
                    columns: cmd.columns,
                    rows: cmd.rows,
                    z_index: cmd.z_index,
                    is_alternate_screen,
                    evicted_base,
                });
                (cmd.quiet == 0).then(|| format!("\x1b_Gi={};OK\x1b\\", cmd.image_id))
            }
            'd' => {
                let target = cmd.delete_target.unwrap_or('a');
                match target {
                    'a' | 'A' => {
                        self.placements.clear();
                        if target == 'A' {
                            self.images.clear();
                        }
                    }
                    'i' | 'I' => {
                        self.placements.retain(|p| p.image_id != cmd.image_id);
                        if target == 'I' {
                            self.images.remove(&cmd.image_id);
                        }
                    }
                    'c' | 'C' => {
                        self.placements.retain(|p| {
                            !(p.is_alternate_screen == is_alternate_screen
                                && p.row == cursor_row
                                && p.col == cursor_col)
                        });
                    }
                    _ => self.placements.clear(),
                }
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed an APC command string (base64 body already in place).
    fn feed(store: &mut KittyGraphicsStore, apc: &str, row: usize) {
        let payload = format!("G{apc}");
        if let Some(cmd) = KittyGraphicsCommand::parse(payload.as_bytes()) {
            store.process_on_screen(cmd, row, 0, false, 0);
        }
    }

    #[test]
    fn unbounded_chunked_upload_hits_the_pending_cap() {
        let mut store = KittyGraphicsStore::new();
        // 16 MiB base64 per APC string is the parser cap; two full chunks sit
        // exactly at the 32 MiB reassembly budget, a third must trip it.
        let chunk = "A".repeat(16 << 20);
        feed(&mut store, &format!("f=24,s=1,v=1,m=1;{chunk}"), 0);
        assert!(store.pending_command.is_some());
        feed(&mut store, &format!("m=1;{chunk}"), 0);
        assert_eq!(store.pending_base64.len(), MAX_PENDING_BASE64_CHARS);
        feed(&mut store, &format!("m=1;{chunk}"), 0);
        assert!(store.pending_command.is_none());
        assert!(store.pending_base64.is_empty());
        // A later chunk starts a fresh, bounded transfer rather than resuming.
        feed(&mut store, &format!("m=1;{chunk}"), 0);
        assert!(store.pending_command.is_some());
        assert!(store.pending_base64.len() <= MAX_PENDING_BASE64_CHARS);
    }

    #[test]
    fn image_store_evicts_oldest_when_over_budget() {
        let mut store = KittyGraphicsStore::new();
        // Each upload is 1 KiB decoded; the count cap (64) fires first.
        for i in 0..80u32 {
            let body = base64::encode(&vec![0u8; 1024]);
            feed(
                &mut store,
                &format!("f=24,s=1,v=1,i={},q=2;{body}", i + 1),
                0,
            );
        }
        assert_eq!(store.images.len(), MAX_IMAGES);
        // The oldest ids (1..=16) were evicted; the newest remain.
        assert!(!store.images.contains_key(&1));
        assert!(store.images.contains_key(&80));
        // Byte budget in isolation: 40 × 7 MiB = 280 MiB trips the 256 MiB
        // cap while staying under the 64-count cap, so the byte check (not
        // the count check) is what the assertions below exercise.
        for i in 0..40u32 {
            let body = base64::encode(&vec![0u8; 7 << 20]);
            feed(
                &mut store,
                &format!("f=24,s=1,v=1,i={},q=2;{body}", 100 + i),
                0,
            );
        }
        let total: usize = store.images.values().map(|i| i.data.len()).sum();
        assert!(total <= MAX_TOTAL_IMAGE_BYTES);
        assert!(store.images.len() < MAX_IMAGES); // count cap never bound here
        assert!(!store.images.contains_key(&100)); // oldest of this run gone
        assert!(store.images.contains_key(&139)); // newest stays
    }

    #[test]
    fn placements_are_capped_and_evicted_oldest_first() {
        let mut store = KittyGraphicsStore::new();
        let body = base64::encode(&vec![0u8; 16]);
        // Upload the image once (`a=t`), then place it repeatedly (`a=p`):
        // without an explicit action the default is transmit-only, which
        // creates no placement.
        feed(&mut store, &format!("a=t,f=24,s=1,v=1,i=1,q=2;{body}"), 0);
        for i in 0..(MAX_PLACEMENTS + 10) {
            feed(&mut store, &format!("a=p,i=1,p={},q=2", i + 1), i);
        }
        assert_eq!(store.placements.len(), MAX_PLACEMENTS);
        // Oldest placements were dropped, so the first pushed placement id is gone.
        assert!(!store.placements.iter().any(|p| p.placement_id == 1));
        assert!(
            store
                .placements
                .iter()
                .any(|p| p.placement_id == MAX_PLACEMENTS as u32 + 10)
        );
    }
}
