//! macOS clipboard via NSPasteboard. There is no change notification, so
//! the change counter is polled.

use crate::data::{Clip, Clipboard, Job, MAX_CLIP};
use objc2::rc::autoreleasepool;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardTypePNG,
    NSPasteboardTypeString, NSPasteboardTypeTIFF,
};
use objc2_foundation::{NSData, NSDictionary, NSString};
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(300);
/// Markers password managers put on the pasteboard (nspasteboard.org).
const SECRET_TYPES: &[&str] = &[
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
];

pub struct MacClipboard {
    /// Change count right after our own last write, so polling skips it.
    own_change: Arc<AtomicIsize>,
}

impl MacClipboard {
    pub fn new() -> MacClipboard {
        MacClipboard {
            own_change: Arc::new(AtomicIsize::new(-1)),
        }
    }

    /// Reports every clipboard change as a job, for the life of the process.
    pub fn watch(&self, jobs: Sender<Job>) {
        let own_change = self.own_change.clone();
        std::thread::spawn(move || {
            let mut last = NSPasteboard::generalPasteboard().changeCount();
            loop {
                std::thread::sleep(POLL_INTERVAL);
                let clip = autoreleasepool(|_| {
                    let pb = NSPasteboard::generalPasteboard();
                    let count = pb.changeCount();
                    if count == last {
                        return None;
                    }
                    last = count;
                    if count == own_change.load(Ordering::SeqCst) {
                        return None;
                    }
                    read(&pb)
                });
                if let Some(clip) = clip {
                    if jobs.send(Job::Clip(clip)).is_err() {
                        return;
                    }
                }
            }
        });
    }
}

fn read(pb: &NSPasteboard) -> Option<Clip> {
    let types: Vec<String> = pb.types()?.iter().map(|t| t.to_string()).collect();
    if types.iter().any(|t| SECRET_TYPES.contains(&t.as_str())) {
        return None;
    }
    let has = |t: &NSString| types.iter().any(|x| *x == t.to_string());
    unsafe {
        if has(NSPasteboardTypeString) {
            let s = pb.stringForType(NSPasteboardTypeString)?.to_string();
            return (!s.is_empty() && s.len() <= MAX_CLIP).then_some(Clip::Text(s));
        }
        let png = if has(NSPasteboardTypePNG) {
            pb.dataForType(NSPasteboardTypePNG)?.to_vec()
        } else if has(NSPasteboardTypeTIFF) {
            // Screenshots and many apps only offer TIFF.
            let tiff = pb.dataForType(NSPasteboardTypeTIFF)?;
            let rep = NSBitmapImageRep::imageRepWithData(&tiff)?;
            rep.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )?
            .to_vec()
        } else {
            return None;
        };
        (!png.is_empty() && png.len() <= MAX_CLIP).then_some(Clip::Png(png))
    }
}

impl Clipboard for MacClipboard {
    fn set(&self, clip: &Clip) {
        autoreleasepool(|_| unsafe {
            let pb = NSPasteboard::generalPasteboard();
            pb.clearContents();
            match clip {
                Clip::Text(t) => {
                    pb.setString_forType(&NSString::from_str(t), NSPasteboardTypeString);
                }
                Clip::Png(p) => {
                    pb.setData_forType(Some(&NSData::with_bytes(p)), NSPasteboardTypePNG);
                }
            }
            self.own_change.store(pb.changeCount(), Ordering::SeqCst);
        });
    }
}
