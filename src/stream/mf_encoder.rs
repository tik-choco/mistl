//! Hardware H.264 encoding through asynchronous Media Foundation transforms.
//! All COM objects stay on the encoder worker thread. Input sample creation
//! is separate from submission so a later DXGI-surface path can reuse the MFT.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use super::native::{CapturedAu, EncodedAu, TARGET_BITRATE_BPS, annex_b_nals};

const MAX_IN_FLIGHT: usize = 8;
const EVENT_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(1);

struct MfRuntime;

impl MfRuntime {
    fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(error.into());
            }
        }
        Ok(Self)
    }
}

impl Drop for MfRuntime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

fn hardware_encoders() -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut ptr = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut ptr,
            &mut count,
        )?;
        let mut activations = Vec::with_capacity(count as usize);
        if !ptr.is_null() {
            for index in 0..count as usize {
                if let Some(activate) = ptr.add(index).read() {
                    activations.push(activate);
                }
            }
            CoTaskMemFree(Some(ptr.cast()));
        }
        Ok(activations)
    }
}

fn friendly_name(activation: &IMFActivate) -> String {
    unsafe {
        let name = (|| -> windows::core::Result<String> {
            let len = activation.GetStringLength(&MFT_FRIENDLY_NAME_Attribute)?;
            let mut buf = vec![0; len as usize + 1];
            activation.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None)?;
            Ok(String::from_utf16_lossy(&buf[..len as usize]))
        })();
        name.unwrap_or_else(|_| "Media Foundation hardware H.264".into())
    }
}

fn video_type(subtype: &GUID, width: u32, height: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let ty = MFCreateMediaType()?;
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        ty.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        ty.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
        ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32)?;
        Ok(ty)
    }
}

fn codec_property(codec: Option<&ICodecAPI>, name: &str, key: &GUID, value: VARIANT) -> bool {
    let result = codec
        .context("ICodecAPI unavailable")
        .and_then(|codec| unsafe { codec.SetValue(key, &value).map_err(Into::into) });
    match result {
        Ok(()) => {
            tracing::debug!(property = name, "hardware encoder property accepted");
            true
        }
        Err(error) => {
            tracing::debug!(property = name, %error, "hardware encoder property rejected");
            false
        }
    }
}

fn configure_codec(codec: Option<&ICodecAPI>, fps: u32) {
    codec_property(
        codec,
        "LowLatencyMode",
        &CODECAPI_AVLowLatencyMode,
        true.into(),
    );
    if !codec_property(
        codec,
        "RateControlMode (CBR)",
        &CODECAPI_AVEncCommonRateControlMode,
        (eAVEncCommonRateControlMode_CBR.0 as u32).into(),
    ) {
        codec_property(
            codec,
            "RateControlMode (LowDelayVBR)",
            &CODECAPI_AVEncCommonRateControlMode,
            (eAVEncCommonRateControlMode_LowDelayVBR.0 as u32).into(),
        );
    }
    codec_property(
        codec,
        "MeanBitRate",
        &CODECAPI_AVEncCommonMeanBitRate,
        TARGET_BITRATE_BPS.into(),
    );
    codec_property(
        codec,
        "GOPSize",
        &CODECAPI_AVEncMPVGOPSize,
        fps.saturating_mul(2).into(),
    );
    codec_property(
        codec,
        "DefaultBPictureCount",
        &CODECAPI_AVEncMPVDefaultBPictureCount,
        0u32.into(),
    );
    codec_property(
        codec,
        "AllowFrameDrops",
        &CODECAPI_AVEncCommonAllowFrameDrops,
        false.into(),
    );
}

struct PendingFrame {
    sample_time: i64,
    capture_time: Duration,
    submitted: Instant,
}

pub(super) struct MfOutput {
    pub(super) au: EncodedAu,
    pub(super) latency: Duration,
}

pub(super) struct MfEncoder {
    name: String,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    input_id: u32,
    output_id: u32,
    width: u32,
    height: u32,
    fps: u32,
    input_credits: usize,
    last_sample_time: Option<i64>,
    pending: VecDeque<PendingFrame>,
    ready: VecDeque<MfOutput>,
    headers: ParameterSets,
    first_output: bool,
    activation: IMFActivate,
    // Drop the COM interfaces before shutting down Media Foundation and COM.
    _runtime: Rc<MfRuntime>,
}

impl MfEncoder {
    pub(super) fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
        ensure!(
            width >= 2 && height >= 2 && fps > 0,
            "invalid hardware encoder dimensions or frame rate"
        );
        let runtime = Rc::new(MfRuntime::new()?);
        let activations = hardware_encoders()?;
        ensure!(
            !activations.is_empty(),
            "no hardware NV12/H.264 encoder MFT found"
        );
        let mut last_error = None;
        for activation in activations {
            let name = friendly_name(&activation);
            match Self::configure(&activation, width, height, fps) {
                Ok((transform, events, codec, input_id, output_id)) => {
                    let mut encoder = Self {
                        name,
                        transform,
                        events,
                        codec,
                        input_id,
                        output_id,
                        width,
                        height,
                        fps,
                        input_credits: 0,
                        last_sample_time: None,
                        pending: VecDeque::new(),
                        ready: VecDeque::new(),
                        headers: ParameterSets::default(),
                        first_output: true,
                        activation,
                        _runtime: runtime.clone(),
                    };
                    encoder.refresh_headers();
                    match encoder
                        .wait_for_input()
                        .context("starting hardware encoder")
                    {
                        Ok(()) => return Ok(encoder),
                        Err(error) => {
                            tracing::debug!(encoder = %encoder.name, %error, "hardware encoder startup failed");
                            last_error = Some(error.context(encoder.name.clone()));
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(encoder = %name, %error, "hardware encoder initialization failed");
                    unsafe {
                        let _ = activation.ShutdownObject();
                    }
                    last_error = Some(error.context(name));
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("no usable hardware encoder")))
    }

    fn configure(
        activation: &IMFActivate,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(
        IMFTransform,
        IMFMediaEventGenerator,
        Option<ICodecAPI>,
        u32,
        u32,
    )> {
        unsafe {
            let transform: IMFTransform = activation.ActivateObject()?;
            let attrs = transform.GetAttributes()?;
            ensure!(
                attrs.GetUINT32(&MF_TRANSFORM_ASYNC)? != 0,
                "hardware MFT is not asynchronous"
            );
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let events = transform.cast::<IMFMediaEventGenerator>()?;
            let (mut inputs, mut outputs) = (0, 0);
            transform.GetStreamCount(&mut inputs, &mut outputs)?;
            ensure!(
                inputs == 1 && outputs == 1,
                "expected a single input and output stream"
            );
            let (mut input_id, mut output_id) = ([0], [0]);
            if let Err(error) = transform.GetStreamIDs(&mut input_id, &mut output_id) {
                // E_NOTIMPL means stream IDs are the zero-based indexes.
                if error.code() != windows::Win32::Foundation::E_NOTIMPL {
                    return Err(error.into());
                }
            }
            let (input_id, output_id) = (input_id[0], output_id[0]);
            let codec = transform.cast::<ICodecAPI>().ok();
            // Some MFTs only permit changing rate control / latency before
            // setting media types.
            configure_codec(codec.as_ref(), fps);
            let output = video_type(&MFVideoFormat_H264, width, height, fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, TARGET_BITRATE_BPS)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
            transform
                .SetOutputType(output_id, &output, 0)
                .context("setting H.264 output type")?;
            let input = video_type(&MFVideoFormat_NV12, width, height, fps)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
            transform
                .SetInputType(input_id, &input, 0)
                .context("setting NV12 input type")?;
            // Stage 1 intentionally uses system-memory samples. No GPU
            // texture or D3D device manager is required by such MFTs.
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok((transform, events, codec, input_id, output_id))
        }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn dimensions(&self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty() || !self.ready.is_empty()
    }

    /// The system-memory sample path can later be replaced with an
    /// IMFDXGIBuffer-backed sample without changing the event pump.
    pub(super) fn submit(
        &mut self,
        nv12: &[u8],
        capture_time: Duration,
        force_idr: bool,
    ) -> Result<()> {
        ensure!(
            nv12.len() == self.width as usize * self.height as usize * 3 / 2,
            "invalid NV12 frame length"
        );
        let sample = unsafe {
            let size = u32::try_from(nv12.len())?;
            let buffer = MFCreateMemoryBuffer(size)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(size)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample
        };
        self.submit_sample(&sample, capture_time, force_idr)
    }

    fn submit_sample(
        &mut self,
        sample: &IMFSample,
        capture_time: Duration,
        force_idr: bool,
    ) -> Result<()> {
        self.wait_for_input()?;
        ensure!(
            self.pending.len() + self.ready.len() < MAX_IN_FLIGHT,
            "hardware encoder pipeline exceeded latency bound"
        );
        let ticks = i64::try_from(capture_time.as_nanos() / 100)?;
        let ticks = self
            .last_sample_time
            .map_or(ticks, |last| ticks.max(last.saturating_add(1)));
        unsafe {
            sample.SetSampleTime(ticks)?;
            sample.SetSampleDuration(10_000_000 / i64::from(self.fps))?;
        }
        if force_idr {
            codec_property(
                self.codec.as_ref(),
                "ForceKeyFrame",
                &CODECAPI_AVEncVideoForceKeyFrame,
                1u32.into(),
            );
        }
        let submitted = Instant::now();
        unsafe {
            self.transform.ProcessInput(self.input_id, sample, 0)?;
        }
        self.input_credits -= 1;
        self.last_sample_time = Some(ticks);
        self.pending.push_back(PendingFrame {
            sample_time: ticks,
            capture_time,
            submitted,
        });
        Ok(())
    }

    fn wait_for_input(&mut self) -> Result<()> {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        while self.input_credits == 0 {
            ensure!(
                Instant::now() < deadline,
                "timed out waiting for hardware encoder input"
            );
            if !self.pump_event()? {
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        Ok(())
    }

    /// Nonblocking output collection, preserving every input's capture time
    /// even when the driver needs multiple input frames before emitting one.
    pub(super) fn poll(&mut self) -> Result<Option<MfOutput>> {
        for _ in 0..64 {
            if let Some(output) = self.ready.pop_front() {
                return Ok(Some(output));
            }
            if !self.pump_event()? {
                break;
            }
        }
        // A driver that requests more inputs may legitimately have a
        // partially filled pipeline. A driver that stops requesting input
        // *and* producing output is stalled.
        if self.input_credits == 0 {
            if let Some(frame) = self.pending.front() {
                ensure!(
                    frame.submitted.elapsed() < EVENT_TIMEOUT,
                    "hardware encoder output stalled"
                );
            }
        }
        Ok(self.ready.pop_front())
    }

    fn pump_event(&mut self) -> Result<bool> {
        let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => event,
            Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        unsafe {
            event.GetStatus()?.ok()?;
            let event_type = MF_EVENT_TYPE(event.GetType()? as i32);
            match event_type {
                kind if kind == METransformNeedInput => {
                    ensure!(
                        event.GetUINT32(&MF_EVENT_MFT_INPUT_STREAM_ID)? == self.input_id,
                        "unexpected MFT input stream"
                    );
                    self.input_credits = self.input_credits.saturating_add(1);
                }
                kind if kind == METransformHaveOutput => self.collect_output()?,
                kind if kind == MEError => bail!("hardware encoder reported MEError"),
                _ => {}
            }
        }
        Ok(true)
    }

    fn refresh_headers(&mut self) {
        unsafe {
            if let Ok(ty) = self.transform.GetOutputCurrentType(self.output_id) {
                if let Ok(size) = ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                    let mut data = vec![0; size as usize];
                    if ty
                        .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut data, None)
                        .is_ok()
                    {
                        self.headers.update(&data);
                    }
                }
            }
        }
    }

    fn renegotiate_output(&mut self) -> Result<()> {
        unsafe {
            let mut index = 0;
            loop {
                let ty = self
                    .transform
                    .GetOutputAvailableType(self.output_id, index)?;
                if ty.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_H264
                    && self.transform.SetOutputType(self.output_id, &ty, 0).is_ok()
                {
                    self.refresh_headers();
                    return Ok(());
                }
                index += 1;
            }
        }
    }

    fn collect_output(&mut self) -> Result<()> {
        unsafe {
            let info = self.transform.GetOutputStreamInfo(self.output_id)?;
            let sample = if info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0
            {
                None
            } else {
                let sample = MFCreateSample()?;
                let buffer = MFCreateAlignedMemoryBuffer(info.cbSize, info.cbAlignment)?;
                sample.AddBuffer(&buffer)?;
                Some(sample)
            };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_id,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0;
            let result =
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
            // Release any COM references returned even on error.
            let sample = ManuallyDrop::take(&mut output.pSample);
            drop(ManuallyDrop::take(&mut output.pEvents));
            match result {
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.renegotiate_output()?;
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
                Ok(()) => {}
            }
            let sample = sample.context("MFT returned no output sample")?;
            let pending = self
                .pending
                .pop_front()
                .context("MFT produced an unsolicited sample")?;
            ensure!(
                sample.GetSampleTime()? == pending.sample_time,
                "hardware encoder reordered or skipped frames"
            );
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let data = if len == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(ptr, len as usize).to_vec()
            };
            buffer.Unlock()?;
            ensure_no_b_slices(&data)?;
            // Some drivers publish the sequence header only after encoding starts.
            if self.headers.sps.is_none() || self.headers.pps.is_none() {
                self.refresh_headers();
            }
            let au = self.headers.access_unit(data, pending.capture_time)?;
            if self.first_output {
                ensure!(
                    au.frame.is_idr,
                    "hardware encoder did not start with an IDR"
                );
                self.first_output = false;
            }
            self.ready.push_back(MfOutput {
                au,
                latency: pending.submitted.elapsed(),
            });
            Ok(())
        }
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activation.ShutdownObject();
        }
    }
}

// Only the first two unsigned Exp-Golomb fields of a VCL NAL are needed:
// first_mb_in_slice and slice_type. Remove emulation-prevention bytes before
// reading the header; B slices are forbidden even if the driver kept order.
fn ensure_no_b_slices(data: &[u8]) -> Result<()> {
    for nal in annex_b_nals(data) {
        if matches!(nal[0] & 0x1f, 1 | 5) {
            let mut rbsp = Vec::with_capacity(24);
            let mut zeros = 0;
            for &byte in nal[1..].iter().take(24) {
                if zeros >= 2 && byte == 3 {
                    zeros = 0;
                    continue;
                }
                zeros = if byte == 0 { zeros + 1 } else { 0 };
                rbsp.push(byte);
            }
            let mut bits = rbsp
                .iter()
                .flat_map(|byte| (0..8).rev().map(move |i| (byte >> i) & 1));
            let mut ue = || -> Option<u32> {
                let mut zeros = 0;
                while bits.next()? == 0 {
                    zeros += 1;
                    if zeros >= 32 {
                        return None;
                    }
                }
                let mut value = 1u32;
                for _ in 0..zeros {
                    value = (value << 1) | u32::from(bits.next()?);
                }
                Some(value - 1)
            };
            ue().context("invalid H.264 first_mb_in_slice")?;
            let slice_type = ue().context("invalid H.264 slice type")?;
            ensure!(
                slice_type <= 9 && slice_type % 5 != 1,
                "hardware encoder emitted a B slice or invalid slice type"
            );
        }
    }
    Ok(())
}

/// Cache parameter sets without their Annex-B start codes, as RTSP expects.
#[derive(Default)]
struct ParameterSets {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParameterSets {
    fn update(&mut self, data: &[u8]) {
        for nal in annex_b_nals(data) {
            match nal[0] & 0x1f {
                7 => self.sps = Some(nal.to_vec()),
                8 => self.pps = Some(nal.to_vec()),
                _ => {}
            }
        }
    }

    fn access_unit(&mut self, data: Vec<u8>, capture_time: Duration) -> Result<EncodedAu> {
        let mut is_idr = false;
        let mut has_sps = false;
        let mut has_pps = false;
        let mut has_slice = false;
        for nal in annex_b_nals(&data) {
            match nal[0] & 0x1f {
                1..=5 => {
                    has_slice = true;
                    is_idr |= nal[0] & 0x1f == 5;
                }
                7 => has_sps = true,
                8 => has_pps = true,
                _ => {}
            }
        }
        ensure!(has_slice, "hardware encoder returned no Annex-B slices");
        self.update(&data);
        let data = if is_idr && !(has_sps && has_pps) {
            let sps = self.sps.as_deref().context("IDR missing SPS")?;
            let pps = self.pps.as_deref().context("IDR missing PPS")?;
            let mut prefixed = Vec::with_capacity(data.len() + sps.len() + pps.len() + 8);
            for nal in [sps, pps] {
                prefixed.extend_from_slice(&[0, 0, 0, 1]);
                prefixed.extend_from_slice(nal);
            }
            for nal in annex_b_nals(&data) {
                if !matches!(nal[0] & 0x1f, 7 | 8) {
                    prefixed.extend_from_slice(&[0, 0, 0, 1]);
                    prefixed.extend_from_slice(nal);
                }
            }
            prefixed
        } else {
            data
        };
        Ok(EncodedAu {
            frame: CapturedAu {
                annex_b: data.into(),
                capture_time,
                is_idr,
            },
            sps: if is_idr || has_sps {
                self.sps.clone()
            } else {
                None
            },
            pps: if is_idr || has_pps {
                self.pps.clone()
            } else {
                None
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_b_slices() {
        // first_mb=0 (1), slice_type=P (1), B (010), I (011).
        ensure_no_b_slices(&[0, 0, 1, 0x41, 0xc0]).unwrap();
        ensure_no_b_slices(&[0, 0, 1, 0x65, 0xb0]).unwrap();
        assert!(ensure_no_b_slices(&[0, 0, 1, 0x41, 0xa0]).is_err());
    }

    #[test]
    fn prepends_only_missing_parameter_sets_on_idrs() {
        let mut sets = ParameterSets::default();
        sets.update(&[0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2]);
        let full = vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3];
        let first = sets.access_unit(full.clone(), Duration::ZERO).unwrap();
        assert_eq!(&first.frame.annex_b[..], full);
        for data in [
            vec![0, 0, 1, 0x65, 4],
            vec![0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 4],
        ] {
            let au = sets.access_unit(data, Duration::ZERO).unwrap();
            let nals: Vec<_> = annex_b_nals(&au.frame.annex_b).collect();
            assert_eq!(nals, [&[0x67, 1][..], &[0x68, 2], &[0x65, 4]]);
            assert!(au.frame.is_idr);
            assert!(au.sps.is_some() && au.pps.is_some());
        }
        let p = sets
            .access_unit(vec![0, 0, 1, 0x41, 4], Duration::ZERO)
            .unwrap();
        assert!(!p.frame.is_idr && p.sps.is_none() && p.pps.is_none());
    }

    #[test]
    #[ignore = "requires a Windows hardware H.264 encoder"]
    fn hardware_h264_smoke() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .try_init();
        {
            let _runtime = MfRuntime::new().expect("Media Foundation startup");
            let activations = hardware_encoders().expect("hardware MFT enumeration");
            if activations.is_empty() {
                println!("SKIP: no hardware NV12/H.264 MFT enumerated");
                return;
            }
            for activation in activations {
                println!("Candidate MFT: {}", friendly_name(&activation));
            }
        }
        let (width, height, fps, count) = (1920, 1080, 30, 60);
        let mut encoder = MfEncoder::new(width, height, fps).expect("hardware MFT initialization");
        println!("MFT: {}", encoder.name());
        let mut nv12 = vec![128u8; (width * height * 3 / 2) as usize];
        let mut stream = Vec::new();
        let mut outputs = 0;
        let mut latency = Duration::ZERO;
        let mut max_delay = 0;
        let mut collect = |output: MfOutput, submitted: usize| {
            let index = outputs;
            assert_eq!(
                output.au.frame.capture_time,
                Duration::from_nanos(index as u64 * 1_000_000_000 / fps as u64)
            );
            if index == 0 || index == 30 {
                assert!(output.au.frame.is_idr, "expected IDR at frame {index}");
            }
            if output.au.frame.is_idr {
                assert!(output.au.sps.is_some() && output.au.pps.is_some());
            }
            max_delay = max_delay.max(submitted - index - 1);
            latency += output.latency;
            stream.extend_from_slice(&output.au.frame.annex_b);
            outputs += 1;
        };
        for index in 0..count {
            for (y, row) in nv12[..(width * height) as usize]
                .chunks_exact_mut(width as usize)
                .enumerate()
            {
                for (x, pixel) in row.iter_mut().enumerate() {
                    *pixel = 16 + (((x / 8 + y / 8 + index * 3) ^ (x / 32 + index)) % 220) as u8;
                }
            }
            encoder
                .submit(
                    &nv12,
                    Duration::from_nanos(index as u64 * 1_000_000_000 / fps as u64),
                    index == 30,
                )
                .unwrap();
            // Pace the test at the configured frame rate, collecting output
            // during the interval just as the worker does when idle.
            let deadline = Instant::now() + Duration::from_secs_f64(1.0 / f64::from(fps));
            while Instant::now() < deadline {
                if let Some(output) = encoder.poll().unwrap() {
                    collect(output, index + 1);
                } else {
                    std::thread::sleep(POLL_INTERVAL);
                }
            }
        }
        // Drain to account for the tail of a multi-frame hardware pipeline.
        unsafe {
            encoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, encoder.input_id as usize)
                .unwrap();
            encoder
                .transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .unwrap();
        }
        let deadline = Instant::now() + EVENT_TIMEOUT;
        while encoder.has_pending() && Instant::now() < deadline {
            if let Some(output) = encoder.poll().unwrap() {
                collect(output, count);
            } else {
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        assert_eq!(outputs, count);
        println!(
            "frames={outputs}, mean latency={:.2}ms, max pipeline delay={max_delay} frames, bitrate={:.3} Mbps",
            latency.as_secs_f64() * 1000.0 / outputs as f64,
            stream.len() as f64 * 8.0 * fps as f64 / outputs as f64 / 1e6
        );
        if let Some(path) = std::env::var_os("MISTL_MF_TEST_OUTPUT") {
            std::fs::write(&path, &stream).unwrap();
            println!("wrote {}", std::path::Path::new(&path).display());
        }
    }
}
