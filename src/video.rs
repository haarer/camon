//! RTSP capture thread: demux + decode with ffmpeg, scaled RGBA frames out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ffmpeg_next as ffmpeg;
use ffmpeg::format::Pixel;
use ffmpeg::media::Type;

#[derive(Clone)]
pub struct Frame {
    pub data: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
}

pub struct VideoReader {
    pub stream: std::sync::mpsc::Receiver<Result<Frame, String>>,
    pub running: Arc<AtomicBool>,
}

impl Drop for VideoReader {
    fn drop(&mut self) {
        // Signal the capture thread; it observes this (or the closed channel)
        // and exits by itself — never join on the UI thread, ffmpeg's blocking
        // socket read can stall for the full 5 s timeout.
        self.running.store(false, Ordering::SeqCst);
    }
}

fn inject_auth(url: &str, user: &str, password: &str) -> String {
    if user.is_empty() || url.contains("@") {
        return url.to_string();
    }
    // rtsp://host/path -> rtsp://user:pass@host/path
    match url.split_once("://") {
        Some((scheme, rest)) => format!("{scheme}://{}:{}@{rest}", urlencode(user), urlencode(password)),
        None => url.to_string(),
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl VideoReader {
    /// Start a capture thread for `rtsp_url`. Frames arrive on `stream`;
    /// a terminal Err ends the thread (caller applies backoff and restarts).
    pub fn start(rtsp_url: &str, user: &str, password: &str) -> Result<VideoReader, String> {
        let _ = ffmpeg::init();
        let url = inject_auth(rtsp_url, user, password);
        let running = Arc::new(AtomicBool::new(true));
        let running2 = running.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Result<Frame, String>>();

        std::thread::Builder::new()
            .name("camon-video".into())
            .spawn(move || {
                if let Err(e) = decode_loop(&url, running2.as_ref(), &tx)
                    && running2.load(Ordering::SeqCst)
                {
                    let _ = tx.send(Err(e));
                }
            })
            .map_err(|e| e.to_string())?;

        Ok(VideoReader { stream: rx, running })
    }
}

/// Open the RTSP source. Try TCP first (reliable across NAT/Wi-Fi), then fall
/// back to UDP: old cameras reject `SETUP ... RTP/AVP/TCP` with
/// `461 Unsupported Transport` and only ever stream over UDP.
fn open_input(url: &str) -> Result<ffmpeg::format::context::Input, String> {
    let mut last_err = String::new();
    for transport in ["tcp", "udp"] {
        let mut opts = ffmpeg::Dictionary::new();
        opts.set("rtsp_transport", transport);
        opts.set("timeout", "5000000"); // us socket I/O timeout
        opts.set("fflags", "nobuffer");
        opts.set("max_delay", "500000");
        match ffmpeg::format::input_with_dictionary(url, opts) {
            Ok(input) => return Ok(input),
            Err(e) => last_err = format!("{e}"),
        }
    }
    Err(format!("open {url}: {last_err}"))
}

fn decode_loop(url: &str, running: &AtomicBool, tx: &std::sync::mpsc::Sender<Result<Frame, String>>) -> Result<(), String> {
    let mut input = open_input(url)?;

    let video_idx = input
        .streams()
        .best(Type::Video)
        .map(|s| s.index())
        .ok_or("no video stream")?;

    let ctx_decoder = ffmpeg::codec::context::Context::from_parameters(
        input.stream(video_idx).ok_or("no video stream")?.parameters(),
    )
    .map_err(|e| format!("decoder params: {e}"))?;
    let mut decoder = ctx_decoder
        .decoder()
        .video()
        .map_err(|e| format!("decoder open: {e}"))?;

    let mut scaler_ctx: Option<ffmpeg::software::scaling::context::Context> = None;
    let mut frame = ffmpeg::util::frame::video::Video::empty();

    let mut receive_frames = |decoder: &mut ffmpeg::decoder::Video,
                              scaler_ctx: &mut Option<ffmpeg::software::scaling::context::Context>|
     -> Result<(), String> {
        while decoder.receive_frame(&mut frame).is_ok() {
            if frame.width() == 0 || frame.height() == 0 {
                continue;
            }
            // (Re)configure when source geometry/pixel format changes (SPS change, stream switch).
            let (fw, fh) = (frame.width(), frame.height());
            let src_fmt = frame.format();
            let cur = scaler_ctx
                .as_ref()
                .map(|s| (s.input().format, s.input().width, s.input().height));
            if cur != Some((src_fmt, fw, fh)) {
                *scaler_ctx = Some(
                    ffmpeg::software::scaling::context::Context::get(
                        src_fmt,
                        fw,
                        fh,
                        Pixel::RGBA,
                        fw,
                        fh,
                        ffmpeg::software::scaling::flag::Flags::BILINEAR,
                    )
                    .map_err(|e| format!("scale setup: {e}"))?,
                );
            }
            let mut out = ffmpeg::util::frame::video::Video::empty();
            scaler_ctx
                .as_mut()
                .unwrap()
                .run(&frame, &mut out)
                .map_err(|e| format!("scale: {e}"))?;
            let w = out.width();
            let h = out.height();
            let stride = out.stride(0);
            let row = (w * 4) as usize;
            let mut data = vec![0u8; row * h as usize];
            let src = out.data(0);
            for y in 0..h as usize {
                data[y * row..(y + 1) * row].copy_from_slice(&src[y * stride..y * stride + row]);
            }
            let f = Frame {
                data: Arc::new(data),
                width: w,
                height: h,
            };
            // Drop frames the UI hasn't consumed (we only want live).
            // A closed receiver means the app dropped us: stop reading.
            if tx.send(Ok(f)).is_err() {
                return Ok(());
            }
        }
        Ok(())
    };

    let mut packet = ffmpeg::Packet::empty();
    loop {
        if !running.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Err(e) = packet.read(&mut input) {
            // EOF or socket/demuxer timeout: surface as error, app reconnects.
            return Err(format!("read: {e}"));
        }
        if packet.stream() != video_idx {
            continue;
        }
        if decoder.send_packet(&packet).is_err() {
            // Some cameras emit weird timestamps; skipping a packet beats dying.
            continue;
        }
        receive_frames(&mut decoder, &mut scaler_ctx)?;
    }
}
