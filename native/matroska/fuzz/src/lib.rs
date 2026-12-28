//! The Matroska reader for libFuzzer, which looks for inputs that reach new code.
//! `run.sh` builds and starts it.

use std::{cell::Cell, io, rc::Rc};

use visual_manager_matroska::{Input, Matroska, parameter_sets};

struct Bytes {
    data: Vec<u8>,
    calls: Rc<Cell<u64>>,
}

impl Input for Bytes {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        self.calls.set(self.calls.get() + 1);
        let rest = usize::try_from(offset)
            .ok()
            .and_then(|offset| self.data.get(offset..))
            .unwrap_or_default();
        let count = rest.len().min(buffer.len());
        buffer[..count].copy_from_slice(&rest[..count]);
        Ok(count)
    }
}

/// The last 8 bytes are the time to look for, and the rest is the file.
fn check(input: &[u8]) {
    let Some((file, target)) = input.split_last_chunk::<8>() else {
        return;
    };
    let go_on: &dyn Fn() -> bool = &|| false;
    let calls = Rc::new(Cell::new(0));
    let data = Bytes {
        data: file.to_vec(),
        calls: Rc::clone(&calls),
    };
    let Ok(mut reader) = Matroska::open(data, go_on) else {
        return;
    };
    let _ = parameter_sets(reader.track.codec, &reader.track.private);

    let first = reader.next_packet(go_on).ok().flatten();
    for _ in 0..50 {
        let Ok(Some(packet)) = reader.next_packet(go_on) else {
            break;
        };
        // A prefix that was removed from every packet has at most 1 KiB.
        assert!(packet.data.len() <= file.len() + 1024);
    }
    for time in [i64::from_le_bytes(*target), 0, i64::MAX, i64::MIN] {
        if reader.seek(time, go_on).is_ok()
            && let Ok(Some(packet)) = reader.next_packet(go_on)
        {
            let is_start = first.as_ref() == Some(&packet);
            assert!(packet.key || is_start, "a seek missed the keyframes");
        }
    }
    for part in [f64::from(target[0]) / 255.0, 0.0, 1.0, f64::NAN] {
        if reader.seek_part(part, go_on).is_ok() {
            let _ = reader.next_packet(go_on);
        }
    }
    reader.rewind();
    assert_eq!(reader.next_packet(go_on).ok().flatten(), first);

    let limit = 6_000 * file.len() as u64 + (64 << 20);
    assert!(reader.read_bytes() < limit, "it reads too much");
    assert!(calls.get() < 3_000_000, "it reads too often");
}

/// # Safety
///
/// libFuzzer passes the address and the length of its input.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn LLVMFuzzerTestOneInput(data: *const u8, size: usize) -> i32 {
    if size > 0 {
        // SAFETY: as described above, and the input outlives this call.
        check(unsafe { std::slice::from_raw_parts(data, size) });
    }
    0
}
