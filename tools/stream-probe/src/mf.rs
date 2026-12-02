//! Use the installed Media Foundation network source and decoder, without an
//! external RTSP parser or codec. Source Reader delivers decoded samples rather
//! than presentation-clock-paced frames.
use std::sync::mpsc::SyncSender;
use std::time::Instant;

use anyhow::{Context, Result};
use serde_json::json;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PropVariantClear, PropVariantToUInt32,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::VT_I4;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PSCreateMemoryPropertyStore};
use windows::core::{HSTRING, Interface};

use crate::bands::{self, Bands, Pixels};
use crate::{Frame, Message, Stamp, event};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

struct Com;
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}
struct Mf;
impl Drop for Mf {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

struct Format {
    w: u32,
    h: u32,
    stride: i32,
}

fn format(reader: &IMFSourceReader) -> Result<Format> {
    unsafe {
        let ty = reader.GetCurrentMediaType(VIDEO)?;
        anyhow::ensure!(
            ty.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12,
            "source reader did not negotiate NV12"
        );
        let size = ty.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let w = (size >> 32) as u32;
        let h = size as u32;
        anyhow::ensure!(
            w > 0 && h > 0 && w <= 16384 && h <= 16384,
            "invalid media dimensions"
        );
        let stride = ty
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or(w as i32);
        anyhow::ensure!(stride >= w as i32, "invalid NV12 stride");
        Ok(Format { w, h, stride })
    }
}

struct Locked<'a>(&'a IMFMediaBuffer);
impl Drop for Locked<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Unlock() };
    }
}

fn decode_sample(sample: &IMFSample, f: &Format, scratch: &mut Vec<u8>) -> Result<Option<Bands>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
            // MF defines the contiguous representation as the minimum pitch
            // for the format, regardless of GPU staging surface alignment.
            let len = two_d.GetContiguousLength()? as usize;
            anyhow::ensure!(len <= 512 * 1024 * 1024, "oversized media buffer");
            scratch.resize(len, 0);
            two_d.ContiguousCopyTo(scratch)?;
            let pixels = Pixels::new(scratch, f.w, f.h, f.w as i32, 1)?;
            return Ok(bands::decode(&pixels, pixels.full()));
        }
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let _guard = Locked(&buffer);
        anyhow::ensure!(
            !ptr.is_null() && len > 0 && len <= 512 * 1024 * 1024,
            "invalid media buffer"
        );
        let data = std::slice::from_raw_parts(ptr, len as usize);
        let pixels = Pixels::new(data, f.w, f.h, f.stride, 1)?;
        Ok(bands::decode(&pixels, pixels.full()))
    }
}

fn flag(flags: u32, f: MF_SOURCE_READER_FLAG) -> bool {
    flags & f.0 as u32 != 0
}

fn network_stats(reader: &IMFSourceReader) -> Result<serde_json::Value> {
    // MF's selected transport may differ from the scheme after rollover.
    unsafe {
        let mut raw = std::ptr::null_mut();
        reader.GetServiceForStream(
            MF_SOURCE_READER_MEDIASOURCE.0 as u32,
            &MFNETSOURCE_STATISTICS_SERVICE,
            &IPropertyStore::IID,
            &mut raw,
        )?;
        anyhow::ensure!(!raw.is_null(), "no network statistics property store");
        let store = IPropertyStore::from_raw(raw);
        let get = |id: MFNETSOURCE_STATISTICS_IDS| -> Result<u32> {
            let key = PROPERTYKEY {
                fmtid: MFNETSOURCE_STATISTICS,
                pid: id.0 as u32,
            };
            let mut value = store.GetValue(&key)?;
            let result = PropVariantToUInt32(&value);
            PropVariantClear(&mut value)?;
            Ok(result?)
        };
        let protocol = get(MFNETSOURCE_PROTOCOL_ID)?;
        let transport = get(MFNETSOURCE_TRANSPORT_ID)?;
        Ok(json!({
            "protocolId": protocol,
            "transportId": transport,
            "transport": match transport as i32 {
                v if v == MFNETSOURCE_UDP.0 => "udp",
                v if v == MFNETSOURCE_TCP.0 => "tcp",
                _ => "unknown",
            }
        }))
    }
}

// The network source's buffering property is not a Source Reader attribute.
// Set it on the property store passed to the resolver, before opening the URL.
fn open_reader(
    url: &str,
    attrs: &IMFAttributes,
    buffer_secs: Option<i32>,
) -> Result<IMFSourceReader> {
    unsafe {
        let Some(seconds) = buffer_secs else {
            return Ok(MFCreateSourceReaderFromURL(&HSTRING::from(url), attrs)?);
        };
        let mut raw = std::ptr::null_mut();
        PSCreateMemoryPropertyStore(&IPropertyStore::IID, &mut raw)?;
        anyhow::ensure!(!raw.is_null(), "no network configuration property store");
        let store = IPropertyStore::from_raw(raw);
        let key = PROPERTYKEY {
            fmtid: MFNETSOURCE_BUFFERINGTIME,
            pid: 0,
        };
        // Microsoft specifies VT_I4 (seconds, not milliseconds).
        let mut value = PROPVARIANT::default();
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = seconds;
        let set = store.SetValue(&key, &value);
        PropVariantClear(&mut value)?;
        set?;
        let resolver = MFCreateSourceResolver()?;
        let mut object_type = MF_OBJECT_INVALID;
        let mut object = None;
        resolver.CreateObjectFromURL(
            &HSTRING::from(url),
            MF_RESOLUTION_MEDIASOURCE.0 as u32,
            &store,
            &mut object_type,
            &mut object,
        )?;
        let source: IMFMediaSource = object.context("no resolved media source")?.cast()?;
        Ok(MFCreateSourceReaderFromMediaSource(&source, attrs)?)
    }
}

pub fn run(
    url: &str,
    low_latency: bool,
    buffer_secs: Option<i32>,
    start: Instant,
    deadline: Instant,
    tx: SyncSender<Message>,
) -> Result<()> {
    anyhow::ensure!(
        ["rtsp://", "rtspu://", "rtspt://"]
            .iter()
            .any(|s| url.starts_with(s)),
        "expected an rtsp://, rtspu://, or rtspt:// URL"
    );
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .context("CoInitializeEx")?;
        let _com = Com;
        MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
        let _mf = Mf;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.context("MFCreateAttributes returned no attributes")?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        if low_latency {
            attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
        }
        event(
            &tx,
            start,
            "opening",
            json!({"scheme":url.split(':').next(),"lowLatency":low_latency,"bufferSecs":buffer_secs}),
            false,
        );
        // Keep the exact scheme; MF performs its own UDP/TCP rollover.
        let reader = open_reader(url, &attrs, buffer_secs).context("open MF source reader")?;
        event(&tx, start, "opened", json!({}), false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .context("deselect all streams")?;
        reader
            .SetStreamSelection(VIDEO, true)
            .context("select first video stream")?;
        let ty = MFCreateMediaType()?;
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader
            .SetCurrentMediaType(VIDEO, None, &ty)
            .context("negotiate decoded NV12")?;
        let mut f = format(&reader).context("get decoded format")?;
        let mut scratch = Vec::new();
        let mut reported_transport = false;
        while Instant::now() < deadline {
            let mut flags = 0;
            let mut pts = 0;
            let mut sample = None;
            reader
                .ReadSample(
                    VIDEO,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut pts),
                    Some(&mut sample),
                )
                .context("IMFSourceReader::ReadSample")?;
            let stamp = Stamp::now(start);
            if flag(flags, MF_SOURCE_READERF_ERROR) {
                anyhow::bail!("ReadSample returned MF_SOURCE_READERF_ERROR (flags {flags:#x})");
            }
            if flag(flags, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED)
                || flag(flags, MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED)
            {
                f = format(&reader).context("refresh format after media type change")?;
                event(
                    &tx,
                    start,
                    "mediaTypeChanged",
                    json!({"flags":flags,"w":f.w,"h":f.h,"stride":f.stride}),
                    false,
                );
            }
            if flag(flags, MF_SOURCE_READERF_STREAMTICK) {
                event(
                    &tx,
                    start,
                    "streamTick",
                    json!({"ptsTime":pts as f64 / 10_000_000.}),
                    false,
                );
            }
            if let Some(sample) = sample {
                let bands = match decode_sample(&sample, &f, &mut scratch) {
                    Ok(b) => b,
                    Err(e) => {
                        event(
                            &tx,
                            start,
                            "sampleError",
                            json!({"message":format!("{e:#}")}),
                            true,
                        );
                        None
                    }
                };
                if tx
                    .send(Message::Frame(Frame {
                        stamp,
                        w: f.w,
                        h: f.h,
                        pts_time: Some(pts as f64 / 10_000_000.),
                        bands,
                        roi: None,
                    }))
                    .is_err()
                {
                    break;
                }
                if !reported_transport {
                    reported_transport = true;
                    let detail = network_stats(&reader)
                        .unwrap_or_else(|e| json!({"unavailable":format!("{e:#}")}));
                    event(&tx, start, "networkTransport", detail, false);
                }
            }
            if flag(flags, MF_SOURCE_READERF_ENDOFSTREAM) {
                event(&tx, start, "endOfStream", json!({}), false);
                break;
            }
        }
    }
    Ok(())
}
