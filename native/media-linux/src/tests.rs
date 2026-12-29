use super::*;
use std::{fs, path::PathBuf, sync::atomic::AtomicUsize};

#[path = "../../core/tests/support/raw.rs"]
#[allow(dead_code)]
mod raw_files;

struct Fixture(PathBuf);

impl Fixture {
    fn new(kind: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "vm-media-unit-{}-{}.{kind}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        if kind == "arw" {
            let thumbnail = raw_files::jpeg(160, 120);
            let preview = raw_files::jpeg(300, 200);
            fs::write(&path, raw_files::arw(1, &preview, &thumbnail)).unwrap();
            return Self(path);
        }
        let pixels = vec![128; 64 * 32 * 3];
        let image = turbojpeg::Image {
            pixels: pixels.as_slice(),
            width: 64,
            pitch: 64 * 3,
            height: 32,
            format: turbojpeg::PixelFormat::RGB,
        };
        let jpeg = turbojpeg::compress(image, 90, turbojpeg::Subsamp::Sub2x2).unwrap();
        fs::write(&path, &*jpeg).unwrap();
        Self(path)
    }

    fn decode(&self, reached: impl FnMut(Stage)) -> Result<Pixels, MediaError> {
        decode_observed(&self.0, 64, &AtomicBool::new(false), reached)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

const KINDS: [&str; 2] = ["jpg", "arw"];
const STAGES: [Stage; 3] = [Stage::Opened, Stage::Read, Stage::Decoded];

#[test]
fn a_file_changed_at_any_stage_is_reported_as_changed() {
    let rewrite = |path: &Path| {
        let mut bytes = fs::read(path).unwrap();
        bytes.push(0);
        fs::write(path, bytes).unwrap();
    };
    let truncate = |path: &Path| fs::write(path, []).unwrap();
    let delete = |path: &Path| fs::remove_file(path).unwrap();
    let replace = |path: &Path| {
        let kind = path.extension().unwrap().to_str().unwrap();
        let other = Fixture::new(kind);
        fs::rename(&other.0, path).unwrap();
    };
    let acts: [&dyn Fn(&Path); 4] = [&rewrite, &truncate, &delete, &replace];
    let cases = acts.into_iter().enumerate();
    for ((index, act), kind) in cases.flat_map(|act| KINDS.map(|kind| (act, kind))) {
        for stage in STAGES {
            let fixture = Fixture::new(kind);
            assert!(fixture.decode(|_| {}).is_ok());
            let result = fixture.decode(|reached| {
                if reached == stage {
                    act(&fixture.0);
                }
            });
            assert_eq!(
                result.err(),
                Some(MediaError::ChangedWhileReading),
                "{index} at {stage:?} of {kind}"
            );
        }
    }
}

#[test]
fn cancelling_stops_at_the_next_stage() {
    let cases = STAGES.into_iter().enumerate();
    for ((index, stage), kind) in cases.flat_map(|stage| KINDS.map(|kind| (stage, kind))) {
        let fixture = Fixture::new(kind);
        let cancelled = AtomicBool::new(false);
        let mut reached = Vec::new();
        let result = decode_observed(&fixture.0, 64, &cancelled, |at| {
            reached.push(at);
            cancelled.store(at == stage, Ordering::Relaxed);
        });
        assert_eq!(result.err(), Some(MediaError::Cancelled));
        assert_eq!(reached, STAGES[..=index]);
    }
}

#[test]
fn a_preview_that_is_not_what_was_found_is_not_decoded() {
    let bytes = raw_files::jpeg(300, 200);
    let in_scans = raw_files::in_scans(&bytes);
    let found = Preview {
        offset: 0,
        length: bytes.len() as u64,
        width: 300,
        height: 200,
        adobe_rgb: false,
        prophoto_rgb: false,
        kept_whole: false,
    };
    let kept_whole = Preview {
        kept_whole: true,
        ..found
    };
    let decode = |bytes: &[u8], preview| picture(bytes.to_vec(), 64, Some(preview), || Ok(()));
    assert!(decode(&bytes, found).is_ok());
    assert!(decode(&in_scans, kept_whole).is_ok());
    // It takes less than was expected.
    assert!(decode(&bytes, kept_whole).is_ok());
    // The estimate of the memory for it would be wrong.
    let wider = Preview {
        width: 301,
        ..found
    };
    let lower = Preview {
        height: 199,
        ..found
    };
    for (bytes, other) in [(&bytes, wider), (&bytes, lower), (&in_scans, found)] {
        let error = decode(bytes, other).err();
        assert_eq!(error, Some(MediaError::Corrupt), "{other:?}");
    }
}

#[test]
fn damaged_pixels_that_many_directories_name_are_decoded_a_few_times_at_most() {
    let mut damaged = raw_files::jpeg(300, 200);
    // Without its end it is not complete.
    damaged.truncate(damaged.len() - 2);
    let length = damaged.len();
    let same = raw_files::sharing(&damaged, &[(0, length); 31]);
    // Every one of these starts somewhere else.
    let nested = raw_files::nested(&damaged, 31);
    let parts: Vec<_> = (0..31).map(|at| (6 * at, nested.len() - 6 * at)).collect();
    let nested = raw_files::sharing(&nested, &parts);
    for (bytes, expected) in [(same, 1), (nested, 3)] {
        let fixture = Fixture::new("arw");
        fs::write(&fixture.0, bytes).unwrap();
        let mut reads = 0;
        let result = fixture.decode(|stage| reads += usize::from(stage == Stage::Read));
        assert_eq!(result.err(), Some(MediaError::Corrupt));
        assert_eq!(reads, expected);
    }
}
