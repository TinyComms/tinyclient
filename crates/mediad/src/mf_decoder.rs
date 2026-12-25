//! The system video decoder MFTs (H.264, HEVC, VP9) with a D3D11 device manager. Accept only NV12
//! output. Samples carry their real presentation time, and every frame an input releases is
//! returned in display order, so a stream with reordered B-frames loses none of them.
use crate::mf_encoder::{self, Platform};
use crate::platform::{PixelFormat, VideoFrame};
use std::mem::ManuallyDrop;
use std::ptr::{self, null_mut};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_DECODER, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::core::{Interface, Result};

/// What a transform decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Codec {
    H264,
    Hevc,
    Vp9,
}

impl Codec {
    fn subtype(self) -> windows::core::GUID {
        match self {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
            Codec::Vp9 => MFVideoFormat_VP90,
        }
    }

    /// Said when the machine lists no decoder: HEVC and VP9 come with a Store extension.
    fn missing(self) -> &'static str {
        match self {
            Codec::H264 => "This PC has no H.264 video decoder.",
            Codec::Hevc => "This PC has no HEVC video decoder. Install 'HEVC Video Extensions' from the Microsoft Store.",
            Codec::Vp9 => "This PC has no VP9 video decoder. Install 'VP9 Video Extensions' from the Microsoft Store.",
        }
    }
}

/// The first software (synchronous) MFT Media Foundation lists for `codec`. Every activate the
/// listing handed out is let go, and the array freed, before this returns.
fn find_transform(codec: Codec) -> std::result::Result<IMFTransform, String> {
    let takes = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec.subtype() };
    let mut list: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    // SAFETY: `takes` outlives the call; the array it fills is MFTEnumEx's own and is freed whole
    // below, after each entry is moved out and dropped to release its activate.
    unsafe {
        MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER, Some(&takes), None, &mut list, &mut count)
            .map_err(|_| codec.missing().to_owned())?;
        let mut found = None;
        if !list.is_null() {
            for at in 0..count as usize {
                if let Some(activate) = (*list.add(at)).take() {
                    if found.is_none() {
                        found = activate.ActivateObject::<IMFTransform>().ok();
                    }
                }
            }
            CoTaskMemFree(Some(list.cast::<core::ffi::c_void>()));
        }
        found.ok_or_else(|| codec.missing().to_owned())
    }
}

pub(crate) struct Decoder {
    codec: Codec,
    transform: IMFTransform,
    _manager: Option<IMFDXGIDeviceManager>,
    size: (u32, u32),
    stride: Option<i32>,
    aperture: Option<Aperture>,
    time: i64,
    alloc_output: bool,
    output_size: u32,
    /// The next pictures are only for the ones after them: they stay on the GPU.
    unread: bool,
    _platform: Platform,
}

impl Decoder {
    pub(crate) fn open() -> std::result::Result<Self, String> {
        let platform = mf_encoder::platform()?;
        // SAFETY: COM and MF remain initialized on this decode worker. The manager owns its
        // device and remains alive until after the MFT is dropped.
        unsafe { Self::start(platform, true, false, Codec::H264) }
            .map_err(|e| format!("open Media Foundation D3D11 H.264 decoder: {e}"))
    }

    /// Opens the system H.264 decoder for file playback (Baseline, Main, High, B-frames).
    /// Tries D3D11 hardware acceleration first and falls back to CPU Media Foundation when no
    /// D3D11 video decoder is available (for example on a VM or remote session).
    pub(crate) fn open_playback() -> std::result::Result<Self, String> {
        Self::open_playback_for(Codec::H264)
    }

    /// [`Self::open_playback`] for HEVC or VP9 too. A machine without the codec's Store extension
    /// answers with the words that say which one to install.
    pub(crate) fn open_playback_for(codec: Codec) -> std::result::Result<Self, String> {
        let platform = mf_encoder::platform()?;
        if codec != Codec::H264 {
            // The clean words for a machine without the extension, not a COM error's.
            drop(find_transform(codec)?);
        }
        // SAFETY: COM and MF remain initialized on this playback worker.
        if let Ok(hw) = unsafe { Self::start(platform, false, false, codec) } {
            return Ok(hw);
        }
        let platform = mf_encoder::platform()?;
        unsafe { Self::start(platform, false, true, codec) }
            .map_err(|e| format!("open Media Foundation {codec:?} playback decoder: {e}"))
    }

    #[cfg(test)]
    pub(crate) fn showing(&self) -> (u32, u32) {
        self.aperture.as_ref().map_or(self.size, |area| (area.width, area.height))
    }

    pub(crate) fn flush(&mut self) {
        self.time = 0;
        // SAFETY: valid initialized MFT on this worker thread.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
    }

    unsafe fn start(platform: Platform, low_latency: bool, cpu_only: bool, codec: Codec) -> Result<Self> {
        unsafe {
            let manager = if cpu_only {
                None
            } else {
                let mut device: Option<ID3D11Device> = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )?;
                let device = device.ok_or_else(invalid)?;
                let _ = device
                    .cast::<ID3D11Multithread>()?
                    .SetMultithreadProtected(true);
                let mut token = 0;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.ok_or_else(invalid)?;
                manager.ResetDevice(&device, token)?;
                Some(manager)
            };

            let transform: IMFTransform = if codec == Codec::H264 {
                CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?
            } else {
                find_transform(codec).map_err(|why| windows::core::Error::new(MF_E_TRANSFORM_TYPE_NOT_SET, why))?
            };
            let attributes = transform.GetAttributes()?;
            if let Some(ref manager) = manager {
                if attributes.GetUINT32(&MF_SA_D3D11_AWARE)? == 0 {
                    return Err(invalid());
                }
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }
            if low_latency {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &codec.subtype())?;
            transform.SetInputType(0, &input, 0)?;
            let mut decoder = Self {
                codec,
                transform,
                _manager: manager,
                size: (0, 0),
                stride: None,
                aperture: None,
                time: 0,
                alloc_output: false,
                output_size: 0,
                unread: false,
                _platform: platform,
            };
            if codec == Codec::H264 {
                decoder.output_type()?;
            } else {
                // HEVC and VP9 name their output types only once the stream's headers are read.
                // The first ProcessOutput says so (STREAM_CHANGE or TYPE_NOT_SET) and asks again.
                let _ = decoder.output_type();
            }
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    fn output_type(&mut self) -> Result<()> {
        // SAFETY: the returned types are owned COM objects. The H.264 MFT has one input and
        // one output with stream ID zero. An initial type may have no size until the SPS.
        unsafe {
            for index in 0.. {
                let output = self.transform.GetOutputAvailableType(0, index)?;
                if output.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.transform.SetOutputType(0, &output, 0)?;
                let size = output.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                self.size = ((size >> 32) as u32, size as u32);
                self.stride = output.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok().map(|v| v as i32);
                self.aperture = display_aperture(&output);
                let info = self.transform.GetOutputStreamInfo(0)?;
                let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32;
                self.alloc_output = (info.dwFlags & provides) == 0;
                self.output_size = info.cbSize.max(self.size.0.saturating_mul(self.size.1).saturating_mul(3) / 2);
                return Ok(());
            }
        }
        unreachable!()
    }

    /// One access unit in, the newest frame it released (if any) out. For the call's receive path,
    /// which shows the latest picture and has no use for a clock. One nobody will see (`read` is
    /// false) comes back with no pixels: bringing them off the GPU is most of a frame's time, and
    /// a viewer catching up has none.
    pub(crate) fn decode(
        &mut self,
        annex_b: &[u8],
        read: bool,
    ) -> std::result::Result<Option<VideoFrame>, String> {
        let time = self.time;
        self.time += 333_333;
        self.unread = !read;
        Ok(self.decode_frames(annex_b, time)?.pop())
    }

    /// One packet (`pts_100ns` is its presentation time in 100 ns units, from the container) in,
    /// and every frame it released out, in display order. A stream with B-frames releases none
    /// for the first packets and several for one later; none is dropped.
    pub(crate) fn decode_frames(
        &mut self,
        data: &[u8],
        pts_100ns: i64,
    ) -> std::result::Result<Vec<VideoFrame>, String> {
        let codec = self.codec;
        // SAFETY: all samples and buffers are owned COM references on this worker.
        unsafe { self.decode_sample(data, pts_100ns) }
            .map_err(|e| format!("Media Foundation {codec:?} decode: {e}"))
    }

    /// The frames still held at the end of the stream (the last reordered B-frames).
    pub(crate) fn drain(&mut self) -> std::result::Result<Vec<VideoFrame>, String> {
        let codec = self.codec;
        // SAFETY: valid initialized MFT on this worker thread.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .and_then(|()| self.pull())
        }
        .map_err(|e| format!("Media Foundation {codec:?} drain: {e}"))
    }

    unsafe fn decode_sample(&mut self, data: &[u8], pts_100ns: i64) -> Result<Vec<VideoFrame>> {
        unsafe {
            let len = u32::try_from(data.len()).map_err(|_| invalid())?;
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut at = null_mut();
            buffer.Lock(&mut at, None, None)?;
            ptr::copy_nonoverlapping(data.as_ptr(), at, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_100ns)?;
            sample.SetSampleDuration(333_333)?;
            self.transform.ProcessInput(0, &sample, 0)?;
            self.pull()
        }
    }

    /// Every output the transform has ready, until it wants more input.
    unsafe fn pull(&mut self) -> Result<Vec<VideoFrame>> {
        unsafe {
            let mut frames = Vec::new();
            // The decoder can release multiple reordered frames for one access unit. Drain
            // them all, in the order it gives them: that is display order.
            for _ in 0..32 {
                let mut slot = [MFT_OUTPUT_DATA_BUFFER::default()];
                if self.alloc_output {
                    let out_sample = MFCreateSample()?;
                    let out_buf = MFCreateMemoryBuffer(self.output_size.max(64))?;
                    out_sample.AddBuffer(&out_buf)?;
                    slot[0].pSample = ManuallyDrop::new(Some(out_sample));
                }
                let mut flags = 0;
                let result = self.transform.ProcessOutput(0, &mut slot, &mut flags);
                let sample = ManuallyDrop::take(&mut slot[0].pSample);
                ManuallyDrop::drop(&mut slot[0].pEvents);
                match result {
                    Ok(()) => {
                        let sample = sample.ok_or_else(invalid)?;
                        let mut frame = if self.unread {
                            VideoFrame { width: self.size.0, height: self.size.1, format: PixelFormat::Nv12, data: Vec::new(), timestamp_us: 0 }
                        } else {
                            self.read_frame(&sample)?
                        };
                        frame.timestamp_us = sample.GetSampleTime().map_or(0, |t| (t / 10).max(0) as u64);
                        frames.push(frame);
                    }
                    Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(frames),
                    Err(err)
                        if err.code() == MF_E_TRANSFORM_STREAM_CHANGE
                            || err.code() == MF_E_TRANSFORM_TYPE_NOT_SET =>
                    {
                        self.output_type()?
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(invalid())
        }
    }

    fn read_frame(&self, sample: &IMFSample) -> Result<VideoFrame> {
        if self._manager.is_none() {
            return self.read_cpu_frame(sample);
        }
        // SAFETY: verify the MFT wrote a D3D11 NV12 surface, then stage it to CPU through
        // IMF2DBuffer2. The locked allocation bounds both copied planes including padding.
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            let surface = buffer.cast::<IMFDXGIBuffer>()?;
            let mut raw = null_mut();
            surface.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            if raw.is_null() {
                return Err(invalid());
            }
            let texture = ID3D11Texture2D::from_raw(raw);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if desc.BindFlags & D3D11_BIND_DECODER.0 as u32 == 0 {
                return Err(invalid());
            }
            let (x, y, width, height) = match &self.aperture {
                Some(area) => (area.x, area.y, area.width, area.height),
                None => (
                    0,
                    0,
                    if self.size.0 > 0 {
                        self.size.0
                    } else {
                        desc.Width
                    },
                    if self.size.1 > 0 {
                        self.size.1
                    } else {
                        desc.Height
                    },
                ),
            };
            let (width, height) = (width & !1, height & !1);
            if width == 0
                || height == 0
                || x.saturating_add(width) > desc.Width
                || y.saturating_add(height) > desc.Height
            {
                return Err(invalid());
            }
            let rows = buffer.cast::<IMF2DBuffer2>()?;
            let (mut first, mut base, mut pitch, mut len) = (null_mut(), null_mut(), 0, 0);
            rows.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut first,
                &mut pitch,
                &mut base,
                &mut len,
            )?;
            let packed = (|| {
                let offset = (first as usize).checked_sub(base as usize)?;
                let (width, height, stride) = (
                    width as usize,
                    height as usize,
                    usize::try_from(pitch).ok()?,
                );
                let luma = offset
                    .checked_add(stride.checked_mul(y as usize)?)?
                    .checked_add(x as usize)?;
                let chroma = offset
                    .checked_add(stride.checked_mul((desc.Height + y / 2) as usize)?)?
                    .checked_add(x as usize)?;
                let end = chroma
                    .checked_add(stride.checked_mul(height / 2 - 1)?)?
                    .checked_add(width)?;
                if base.is_null()
                    || first.is_null()
                    || stride < x as usize + width
                    || end > len as usize
                {
                    return None;
                }
                let mut data = Vec::with_capacity(width * height * 3 / 2);
                for (start, count) in [(luma, height), (chroma, height / 2)] {
                    for row in 0..count {
                        data.extend_from_slice(std::slice::from_raw_parts(
                            base.add(start + row * stride),
                            width,
                        ));
                    }
                }
                Some(data)
            })();
            rows.Unlock2D()?;
            Ok(VideoFrame {
                width,
                height,
                format: PixelFormat::Nv12,
                data: packed.ok_or_else(invalid)?,
                timestamp_us: 0,
            })
        }
    }

    fn read_cpu_frame(&self, sample: &IMFSample) -> Result<VideoFrame> {
        // SAFETY: the sample buffer is owned by this worker for the duration of Lock/Unlock.
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let coded_w = self.size.0;
            let coded_h = self.size.1;
            let (x, y, width, height) = match &self.aperture {
                Some(area) => (area.x, area.y, area.width, area.height),
                None => (0, 0, coded_w, coded_h),
            };
            let (width, height) = (width & !1, height & !1);
            if width == 0
                || height == 0
                || coded_w == 0
                || coded_h == 0
                || x.saturating_add(width) > coded_w
                || y.saturating_add(height) > coded_h
            {
                return Err(invalid());
            }
            let stride = self
                .stride
                .and_then(|s| usize::try_from(s).ok())
                .filter(|&s| s >= coded_w as usize)
                .unwrap_or(coded_w as usize);
            let mut ptr = null_mut();
            let mut max_len = 0;
            let mut cur_len = 0;
            buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))?;
            let packed = (|| {
                let len = cur_len as usize;
                let (w, h) = (width as usize, height as usize);
                let luma = stride.checked_mul(y as usize)?.checked_add(x as usize)?;
                let chroma = stride
                    .checked_mul((coded_h + y / 2) as usize)?
                    .checked_add(x as usize)?;
                let end = chroma.checked_add(stride.checked_mul(h / 2 - 1)?)?.checked_add(w)?;
                if ptr.is_null() || end > len {
                    return None;
                }
                let mut data = Vec::with_capacity(w * h * 3 / 2);
                for (start, count) in [(luma, h), (chroma, h / 2)] {
                    for row in 0..count {
                        data.extend_from_slice(std::slice::from_raw_parts(
                            ptr.add(start + row * stride),
                            w,
                        ));
                    }
                }
                Some(data)
            })();
            buffer.Unlock()?;
            Ok(VideoFrame {
                width,
                height,
                format: PixelFormat::Nv12,
                data: packed.ok_or_else(invalid)?,
                timestamp_us: 0,
            })
        }
    }
}

struct Aperture {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// The H.264 MFT can return a coded size of 1920×1088 for a visible 1920×1080 picture.
fn display_aperture(media_type: &IMFMediaType) -> Option<Aperture> {
    for key in [MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_GEOMETRIC_APERTURE] {
        let mut bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
        let mut written = 0;
        // SAFETY: a media-type blob with the documented MFVideoArea layout. All fields
        // are integers, and the exact byte count is checked before reading the structure.
        let area = unsafe {
            if media_type
                .GetBlob(&key, &mut bytes, Some(&mut written))
                .is_err()
                || written as usize != bytes.len()
            {
                continue;
            }
            bytes.as_ptr().cast::<MFVideoArea>().read_unaligned()
        };
        let (x, y) = (area.OffsetX.value, area.OffsetY.value);
        if x >= 0
            && y >= 0
            && x % 2 == 0
            && y % 2 == 0
            && area.OffsetX.fract == 0
            && area.OffsetY.fract == 0
            && area.Area.cx > 0
            && area.Area.cy > 0
        {
            return Some(Aperture {
                x: x as u32,
                y: y as u32,
                width: area.Area.cx as u32,
                height: area.Area.cy as u32,
            });
        }
    }
    None
}

fn invalid() -> windows::core::Error {
    windows::core::Error::new(
        MF_E_INVALIDMEDIATYPE,
        "Invalid hardware H.264 media type or surface",
    )
}
