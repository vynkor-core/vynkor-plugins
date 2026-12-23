//! The microphone on macOS through an AudioQueue, inside this process.
//!
//! macOS ships no command-line recorder. The queue converts whatever the
//! device delivers to the PCM that was asked for, so there is nothing to
//! resample here.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::mpsc;
use vynkor_mac_native::core_foundation::base::TCFType;
use vynkor_mac_native::core_foundation::string::{CFString, CFStringRef};
use vynkor_mac_native::permission::{self, Microphone};

use crate::recorders::RecorderProcess;

type QueueRef = *mut c_void;

const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
/// Signed integers, packed, little-endian.
const PCM_FLAGS: u32 = (1 << 2) | (1 << 3);
const CURRENT_DEVICE: u32 = u32::from_be_bytes(*b"aqcd");
const BUFFERS: usize = 4;
const BUFFERS_PER_SECOND: u32 = 25;
/// Buffers waiting for a slow reader, about ten seconds. Later ones are lost.
const BACKLOG: usize = 256;

#[repr(C)]
struct StreamFormat {
    sample_rate: f64,
    format: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

#[repr(C)]
struct Buffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
    user: *mut c_void,
    packet_capacity: u32,
    packets: *mut c_void,
    packet_count: u32,
}

type InputCallback =
    extern "C" fn(*mut c_void, QueueRef, *mut Buffer, *const c_void, u32, *const c_void);

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioQueueNewInput(
        format: *const StreamFormat,
        callback: InputCallback,
        user: *mut c_void,
        run_loop: *const c_void,
        mode: *const c_void,
        flags: u32,
        out: *mut QueueRef,
    ) -> i32;
    fn AudioQueueAllocateBuffer(queue: QueueRef, size: u32, out: *mut *mut Buffer) -> i32;
    fn AudioQueueEnqueueBuffer(
        queue: QueueRef,
        buffer: *mut Buffer,
        count: u32,
        packets: *const c_void,
    ) -> i32;
    fn AudioQueueSetProperty(queue: QueueRef, id: u32, data: *const c_void, size: u32) -> i32;
    fn AudioQueueStart(queue: QueueRef, at: *const c_void) -> i32;
    fn AudioQueueDispose(queue: QueueRef, now: u8) -> i32;
}

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

const SYSTEM_OBJECT: u32 = 1;
const GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const DEVICES: u32 = u32::from_be_bytes(*b"dev#");
const DEVICE_UID: u32 = u32::from_be_bytes(*b"uid ");
const OBJECT_NAME: u32 = u32::from_be_bytes(*b"lnam");

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyDataSize(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        out: *mut c_void,
    ) -> i32;
}

fn address(selector: u32) -> Address {
    Address {
        selector,
        scope: GLOBAL,
        element: 0,
    }
}

fn device_text(device: u32, selector: u32) -> Option<String> {
    let mut text: CFStringRef = std::ptr::null();
    let mut size = std::mem::size_of::<CFStringRef>() as u32;
    // SAFETY: both selectors return one retained CFString.
    unsafe {
        let status = AudioObjectGetPropertyData(
            device,
            &address(selector),
            0,
            std::ptr::null(),
            &mut size,
            (&mut text as *mut CFStringRef).cast(),
        );
        (status == 0 && !text.is_null()).then(|| CFString::wrap_under_create_rule(text).to_string())
    }
}

/// `(uid, name)` of every audio device.
pub fn devices() -> Vec<(String, String)> {
    let mut size = 0u32;
    // SAFETY: a size query with valid pointers.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            SYSTEM_OBJECT,
            &address(DEVICES),
            0,
            std::ptr::null(),
            &mut size,
        )
    };
    if status != 0 {
        return Vec::new();
    }
    let mut ids = vec![0u32; size as usize / std::mem::size_of::<u32>()];
    // SAFETY: `ids` holds `size` bytes.
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &address(DEVICES),
            0,
            std::ptr::null(),
            &mut size,
            ids.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return Vec::new();
    }
    ids.truncate(size as usize / std::mem::size_of::<u32>());
    ids.into_iter()
        .filter_map(|id| {
            let uid = device_text(id, DEVICE_UID)?;
            let name = device_text(id, OBJECT_NAME).unwrap_or_else(|| uid.clone());
            Some((uid, name))
        })
        .collect()
}

/// A device by its UID or by the name System Settings shows.
fn find_uid(wanted: &str, list: &[(String, String)]) -> Result<String, String> {
    list.iter()
        .find(|(uid, _)| uid == wanted)
        .or_else(|| {
            list.iter()
                .find(|(_, name)| name.eq_ignore_ascii_case(wanted))
        })
        .map(|(uid, _)| uid.clone())
        .ok_or_else(|| {
            let names: Vec<&str> = list.iter().map(|(_, n)| n.as_str()).collect();
            format!(
                "ERR_MIC_BAD_PARAMS: no audio device '{wanted}' (known: {})",
                names.join(", ")
            )
        })
}

type Sender = mpsc::Sender<Vec<u8>>;

extern "C" fn on_audio(
    user: *mut c_void,
    queue: QueueRef,
    buffer: *mut Buffer,
    _time: *const c_void,
    _packets: u32,
    _descriptions: *const c_void,
) {
    // SAFETY: `user` is the sender boxed in `start` and freed only after the
    // queue is disposed of; the buffer belongs to us until it is re-queued.
    unsafe {
        let sender = &*(user as *const Sender);
        let size = (*buffer).size as usize;
        if size > 0 {
            let data = std::slice::from_raw_parts((*buffer).data.cast::<u8>(), size);
            // this is the audio thread: drop sound rather than wait
            let _ = sender.try_send(data.to_vec());
        }
        AudioQueueEnqueueBuffer(queue, buffer, 0, std::ptr::null());
    }
}

/// A running queue. Dropping it stops the microphone.
struct Queue {
    raw: QueueRef,
    sender: *mut Sender,
}

// SAFETY: AudioQueue calls may come from any thread, and the sender is Sync.
unsafe impl Send for Queue {}

impl Drop for Queue {
    fn drop(&mut self) {
        // SAFETY: a synchronous dispose returns after the last callback, so
        // nothing uses the sender when it is freed.
        unsafe {
            AudioQueueDispose(self.raw, 1);
            drop(Box::from_raw(self.sender));
        }
    }
}

pub struct CoreAudioRecorder {
    queue: Option<Queue>,
    pcm: Option<Pcm>,
}

impl RecorderProcess for CoreAudioRecorder {
    fn take_stdout(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
        self.pcm.take().map(|p| Box::new(p) as _)
    }

    fn start_kill(&mut self) {
        // closes the channel, which the reader sees as the end of the stream
        self.queue = None;
    }
}

struct Pcm {
    receiver: mpsc::Receiver<Vec<u8>>,
    rest: VecDeque<u8>,
}

impl AsyncRead for Pcm {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.rest.is_empty() {
            match self.receiver.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(data)) => self.rest = data.into(),
            }
        }
        let (head, _) = self.rest.as_slices();
        let n = head.len().min(out.remaining());
        out.put_slice(&head[..n]);
        self.rest.drain(..n);
        Poll::Ready(Ok(()))
    }
}

/// Start recording. `args` come from `recorders::build_args`: rate, channels
/// and, optionally, the device.
pub fn start(args: &[String]) -> Result<CoreAudioRecorder, String> {
    let number = |i: usize| args.get(i).and_then(|v| v.parse::<u32>().ok());
    let (Some(rate), Some(channels)) = (number(0), number(1)) else {
        return Err("ERR_MIC_BAD_PARAMS: rate and channels are missing".into());
    };
    if permission::microphone() == Microphone::Denied {
        return Err(format!(
            "ERR_MIC_PERMISSION_DENIED: {}",
            permission::MICROPHONE_HELP
        ));
    }
    let uid = args.get(2).map(|d| find_uid(d, &devices())).transpose()?;

    let frame = channels * 2;
    let format = StreamFormat {
        sample_rate: rate.into(),
        format: LINEAR_PCM,
        flags: PCM_FLAGS,
        bytes_per_packet: frame,
        frames_per_packet: 1,
        bytes_per_frame: frame,
        channels,
        bits: 16,
        reserved: 0,
    };
    let (sender, receiver) = mpsc::channel(BACKLOG);
    let sender = Box::into_raw(Box::new(sender));
    let mut raw: QueueRef = std::ptr::null_mut();
    // SAFETY: `format` and `raw` are valid; `sender` outlives the queue.
    let status = unsafe {
        AudioQueueNewInput(
            &format,
            on_audio,
            sender.cast(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            &mut raw,
        )
    };
    if status != 0 {
        // SAFETY: no queue was made, so nobody else holds the sender.
        drop(unsafe { Box::from_raw(sender) });
        return Err(failed("open the microphone", status));
    }
    let queue = Queue { raw, sender };
    if let Some(uid) = uid {
        let uid = CFString::new(&uid);
        let uid_ref: CFStringRef = uid.as_concrete_TypeRef();
        // SAFETY: the property takes a pointer to one CFString reference.
        let status = unsafe {
            AudioQueueSetProperty(
                queue.raw,
                CURRENT_DEVICE,
                (&uid_ref as *const CFStringRef).cast(),
                std::mem::size_of::<CFStringRef>() as u32,
            )
        };
        if status != 0 {
            return Err(failed("use this device", status));
        }
    }
    let size = (rate / BUFFERS_PER_SECOND).max(1) * frame;
    for _ in 0..BUFFERS {
        let mut buffer: *mut Buffer = std::ptr::null_mut();
        // SAFETY: a live queue; the buffer is freed together with it.
        let status = unsafe {
            match AudioQueueAllocateBuffer(queue.raw, size, &mut buffer) {
                0 => AudioQueueEnqueueBuffer(queue.raw, buffer, 0, std::ptr::null()),
                e => e,
            }
        };
        if status != 0 {
            return Err(failed("prepare recording", status));
        }
    }
    // SAFETY: a live queue.
    let status = unsafe { AudioQueueStart(queue.raw, std::ptr::null()) };
    if status != 0 {
        return Err(failed("start recording", status));
    }
    Ok(CoreAudioRecorder {
        queue: Some(queue),
        pcm: Some(Pcm {
            receiver,
            rest: VecDeque::new(),
        }),
    })
}

fn failed(what: &str, status: i32) -> String {
    format!("ERR_MIC_SPAWN_FAILED: macOS could not {what} (error {status})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn devices_are_found_by_uid_or_name() {
        let list = [
            (
                "BuiltInMicrophoneDevice".into(),
                "MacBook Pro Microphone".into(),
            ),
            ("AA-BB".into(), "AirPods".into()),
        ];
        assert_eq!(find_uid("AA-BB", &list).unwrap(), "AA-BB");
        assert_eq!(
            find_uid("macbook pro microphone", &list).unwrap(),
            "BuiltInMicrophoneDevice"
        );
        let e = find_uid("Yeti", &list).unwrap_err();
        assert!(e.contains("AirPods"), "{e}");
    }

    #[tokio::test]
    async fn pcm_is_read_in_order_and_ends() {
        let (tx, receiver) = mpsc::channel(4);
        tx.try_send(vec![1, 2, 3]).unwrap();
        tx.try_send(vec![4, 5]).unwrap();
        drop(tx);
        let mut pcm = Pcm {
            receiver,
            rest: VecDeque::new(),
        };
        let mut two = [0u8; 2];
        pcm.read_exact(&mut two).await.unwrap();
        assert_eq!(two, [1, 2]);
        let mut all = Vec::new();
        pcm.read_to_end(&mut all).await.unwrap();
        assert_eq!(all, [3, 4, 5]);
    }

    /// Records for a moment. A Mac without any input device fails cleanly.
    #[tokio::test]
    #[ignore = "uses the microphone"]
    async fn live_recording() {
        println!("devices: {:?}", devices());
        println!("permission: {:?}", permission::microphone());
        let mut rec = start(&["16000".into(), "1".into()]).unwrap();
        let mut pcm = rec.take_stdout().unwrap();
        let mut half_second = vec![0u8; 16000];
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            pcm.read_exact(&mut half_second),
        )
        .await
        .expect("no sound within ten seconds")
        .unwrap();
        rec.start_kill();
        let mut rest = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pcm.read_to_end(&mut rest),
        )
        .await
        .expect("the stream ends after a stop")
        .unwrap();
    }
}
