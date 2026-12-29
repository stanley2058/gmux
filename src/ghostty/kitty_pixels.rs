//! Reads Kitty image pixels without hashing or copying them more than needed.

use std::cell::RefCell;
use std::collections::hash_map::{DefaultHasher, Entry};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Weak};

use super::{ffi, Error, GhosttyResultExt, KittyImageFormat};

/// What is known about the images on screen, by image ID. Hashing megabytes on
/// every render would be too slow.
#[derive(Debug, Default)]
pub(super) struct KittyFingerprints(RefCell<HashMap<u32, KnownImage>>);

#[derive(Debug)]
struct KnownImage {
    generation: u64,
    fingerprint: u64,
    /// The last copy, for as long as a client still has to receive it.
    copy: Weak<Vec<u8>>,
}

/// The pixels of the images in one listing. An image drawn as Unicode
/// placeholders has a placement for each row, and they all share one copy.
pub(super) struct KittyPixels<'a> {
    fingerprints: &'a KittyFingerprints,
    seen: HashMap<u32, u64>,
    copies: HashMap<u32, Arc<Vec<u8>>>,
}

impl KittyFingerprints {
    pub(super) fn listing(&self) -> KittyPixels<'_> {
        KittyPixels {
            fingerprints: self,
            seen: HashMap::new(),
            copies: HashMap::new(),
        }
    }
}

impl KittyPixels<'_> {
    pub(super) fn fingerprint(
        &mut self,
        image: ffi::GhosttyKittyGraphicsImage,
        image_id: u32,
        pixels: &[u8],
        size: (u32, u32),
        format: KittyImageFormat,
    ) -> Result<u64, Error> {
        if let Some(fingerprint) = self.seen.get(&image_id) {
            return Ok(*fingerprint);
        }
        let generation = generation(image)?;
        let mut known = self.fingerprints.0.borrow_mut();
        let fingerprint = match known.entry(image_id) {
            Entry::Occupied(entry) if entry.get().generation == generation => {
                entry.get().fingerprint
            }
            entry => {
                let fingerprint = fingerprint(pixels, size, format);
                entry.insert_entry(KnownImage {
                    generation,
                    fingerprint,
                    copy: Weak::new(),
                });
                fingerprint
            }
        };
        self.seen.insert(image_id, fingerprint);
        Ok(fingerprint)
    }

    pub(super) fn copy(&mut self, image_id: u32, pixels: &[u8]) -> Arc<Vec<u8>> {
        self.copies
            .entry(image_id)
            .or_insert_with(|| {
                let mut known = self.fingerprints.0.borrow_mut();
                let known = known.get_mut(&image_id);
                if let Some(copy) = known.as_ref().and_then(|known| known.copy.upgrade()) {
                    return copy;
                }
                let copy = Arc::new(pixels.to_vec());
                if let Some(known) = known {
                    known.copy = Arc::downgrade(&copy);
                }
                copy
            })
            .clone()
    }

    /// Forgets the images that were not listed.
    pub(super) fn finish(self) {
        self.fingerprints
            .0
            .borrow_mut()
            .retain(|image_id, _| self.seen.contains_key(image_id));
    }
}

fn generation(image: ffi::GhosttyKittyGraphicsImage) -> Result<u64, Error> {
    let mut generation = 0u64;
    // SAFETY: the image is live and this value is documented as a uint64_t.
    unsafe {
        ffi::ghostty_kitty_graphics_image_get(
            image,
            ffi::GhosttyKittyGraphicsImageData_GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_GENERATION,
            (&mut generation as *mut u64).cast(),
        )
        .into_result()?;
    }
    Ok(generation)
}

fn fingerprint(pixels: &[u8], size: (u32, u32), format: KittyImageFormat) -> u64 {
    let mut hasher = DefaultHasher::new();
    size.hash(&mut hasher);
    format.hash(&mut hasher);
    pixels.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use base64::Engine;

    use crate::ghostty::Terminal;

    fn send(terminal: &mut Terminal, action: &str, pixels: &[u8]) {
        let data = base64::engine::general_purpose::STANDARD.encode(pixels);
        let mut chunks = data.as_bytes().chunks(4096).peekable();
        let mut control = format!("{action},f=32,s=100,v=100,");
        while let Some(chunk) = chunks.next() {
            let more = u8::from(chunks.peek().is_some());
            let chunk = std::str::from_utf8(chunk).unwrap();
            terminal.write(format!("\x1b_G{control}m={more};{chunk}\x1b\\").as_bytes());
            control.clear();
        }
    }

    fn terminal() -> Terminal {
        let mut terminal = Terminal::new(10, 5, 0).unwrap();
        terminal.enable_kitty_graphics().unwrap();
        terminal.resize(10, 5, 8, 16).unwrap();
        terminal
    }

    #[test]
    fn a_copy_is_reused_only_while_it_is_held_and_current() {
        let mut terminal = terminal();
        let mut pixels = vec![1u8; 100 * 100 * 4];
        send(&mut terminal, "a=T,i=7,p=1,q=2", &pixels);
        let held = terminal.kitty_image_placements().unwrap().remove(0).data;
        let again = terminal.kitty_image_placements().unwrap().remove(0).data;
        assert!(std::sync::Arc::ptr_eq(&held, &again));

        pixels[0] = 9;
        send(&mut terminal, "a=T,i=7,p=1,q=2", &pixels);
        let changed = terminal.kitty_image_placements().unwrap().remove(0).data;
        assert_eq!(*changed, pixels);
    }

    #[test]
    fn a_single_changed_pixel_changes_the_fingerprint() {
        let mut terminal = terminal();
        let mut pixels = vec![1u8; 100 * 100 * 4];
        send(&mut terminal, "a=T,i=7,p=1,q=2", &pixels);
        let first = terminal.kitty_image_placements().unwrap();
        let again = terminal.kitty_image_placements().unwrap();
        assert_eq!(first, again);

        pixels[12_345] = 2;
        send(&mut terminal, "a=t,i=7,q=2", &pixels);
        send(&mut terminal, "a=T,i=7,p=1,q=2", &pixels);
        let changed = terminal.kitty_image_placements().unwrap();
        assert_eq!(changed[0].data_len, first[0].data_len);
        assert_ne!(changed[0].data_fingerprint, first[0].data_fingerprint);

        send(&mut terminal, "a=T,i=7,p=1,q=2", &pixels);
        let resent = terminal.kitty_image_placements().unwrap();
        assert_eq!(resent[0].data_fingerprint, changed[0].data_fingerprint);
    }

    #[test]
    fn placements_of_one_image_share_its_pixels() {
        let mut terminal = terminal();
        send(
            &mut terminal,
            "a=T,i=7,p=1,c=1,r=1,q=2",
            &[1; 100 * 100 * 4],
        );
        terminal.write(b"\x1b_Ga=p,i=7,p=2,c=1,r=1,q=2\x1b\\");

        let placements = terminal.kitty_image_placements().unwrap();

        assert_eq!(placements.len(), 2);
        assert!(std::sync::Arc::ptr_eq(
            &placements[0].data,
            &placements[1].data
        ));
    }

    #[test]
    fn images_load_neither_from_shared_memory_nor_from_files() {
        let encode = |text: &[u8]| base64::engine::general_purpose::STANDARD.encode(text);
        let mut terminal = terminal();

        let dir = crate::test_support::TestDir::new();
        let path = dir.0.join("pixel.rgba");
        std::fs::write(&path, [1, 2, 3, 255]).unwrap();
        let file = encode(path.as_os_str().as_encoded_bytes());
        terminal.write(format!("\x1b_Ga=T,t=f,f=32,s=1,v=1,i=8,q=2;{file}\x1b\\").as_bytes());
        assert!(terminal.kitty_image_placements().unwrap().is_empty());

        let name = std::ffi::CString::new(format!("/gmux-image-{}", std::process::id())).unwrap();
        // A newly extended object contains zeros, one black RGB pixel. macOS
        // does not support write(2) on a shared memory descriptor.
        // SAFETY: the name is NUL-terminated and we exclusively own the new object.
        unsafe {
            let flags = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR;
            let mode: libc::c_uint = 0o600;
            let fd = libc::shm_open(name.as_ptr(), flags, mode);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            assert_eq!(libc::ftruncate(fd, 3), 0);
            libc::close(fd);
        }
        let shared = encode(name.as_bytes());
        terminal.write(format!("\x1b_Ga=T,t=s,f=24,s=1,v=1,i=9,q=2;{shared}\x1b\\").as_bytes());
        // SAFETY: the name is a valid C string.
        let left_alone = unsafe { libc::shm_unlink(name.as_ptr()) } == 0;
        assert!(left_alone);
        assert!(terminal.kitty_image_placements().unwrap().is_empty());
    }
}
