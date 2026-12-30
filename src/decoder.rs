use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, Type,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescription, CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMTimeInvalid,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVPixelBufferPool, kCVPixelBufferHeightKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTPixelTransferSession, VTSessionSetProperty,
    kVTDecompressionPropertyKey_RealTime,
};
use parking_lot::Mutex;

use crate::h264;
use crate::h265;

/// CVPixelBuffer is safe to move across threads; Apple retain/release is atomic.
#[derive(Clone)]
pub struct PixelBuffer(pub CFRetained<CVPixelBuffer>);

unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

#[derive(Clone)]
pub struct DecodedFrame {
    pub buffer: PixelBuffer,
    pub width: u32,
    pub height: u32,
}

/// Reusable `CVPixelBufferPool` for 420f Metal-compatible IOSurface buffers.
/// Avoids per-frame kernel IOSurface allocation when pixel transfer or overlay compositing is needed.
pub struct FullRangeBufferPool {
    pool: Option<CFRetained<CVPixelBufferPool>>,
    width: usize,
    height: usize,
}

unsafe impl Send for FullRangeBufferPool {}

impl FullRangeBufferPool {
    pub fn new() -> Self {
        Self {
            pool: None,
            width: 0,
            height: 0,
        }
    }

    pub fn acquire(&mut self, width: usize, height: usize) -> Result<CFRetained<CVPixelBuffer>> {
        if self.pool.is_none() || self.width != width || self.height != height {
            self.pool = Some(create_full_range_pool(width, height)?);
            self.width = width;
            self.height = height;
        }
        let pool = self.pool.as_ref().unwrap();
        let mut ptr: *mut CVPixelBuffer = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferPool::create_pixel_buffer(None, pool, NonNull::new(&mut ptr).unwrap())
        };
        if status != 0 || ptr.is_null() {
            bail!("无法从缓冲池获取像素缓冲: {status}");
        }
        cf_from_create(ptr)
    }
}

type FrameOutputFn = Box<dyn Fn(DecodedFrame, Duration) + Send + Sync>;

struct TransferFallback {
    transfer: Option<CFRetained<VTPixelTransferSession>>,
    pool: FullRangeBufferPool,
}

unsafe impl Send for TransferFallback {}

impl Drop for TransferFallback {
    fn drop(&mut self) {
        if let Some(transfer) = self.transfer.take() {
            unsafe { transfer.invalidate() };
        }
    }
}

/// Context owned by the decoder (pinned on the heap via `Box`) and passed as
/// `decompressionOutputRefCon` to VideoToolbox's static C callback.
/// Eliminates per-frame Objective-C `RcBlock` allocation and enables async pipelining.
struct CallbackContext {
    epoch: Instant,
    latest: Arc<Mutex<Option<DecodedFrame>>>,
    on_frame: Option<FrameOutputFn>,
    fallback: Mutex<TransferFallback>,
}

unsafe extern "C-unwind" fn vt_output_callback(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    info_flags: VTDecodeInfoFlags,
    image_buffer: *mut CVImageBuffer,
    _pts: CMTime,
    _duration: CMTime,
) {
    if status != 0 || image_buffer.is_null() || info_flags.contains(VTDecodeInfoFlags::FrameDropped)
    {
        return;
    }
    if decompression_output_ref_con.is_null() {
        return;
    }
    let ctx = unsafe { &*(decompression_output_ref_con as *const CallbackContext) };
    let Some(ptr) = NonNull::new(image_buffer as *mut CVPixelBuffer) else {
        return;
    };
    let buffer = unsafe { CFRetained::retain(ptr) };
    let frame = DecodedFrame {
        width: CVPixelBufferGetWidth(&buffer) as u32,
        height: CVPixelBufferGetHeight(&buffer) as u32,
        buffer: PixelBuffer(buffer),
    };

    let frame = if CVPixelBufferGetPixelFormatType(&frame.buffer.0)
        == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
    {
        frame
    } else {
        let fb = &mut *ctx.fallback.lock();
        match convert_full_range(&mut fb.transfer, &mut fb.pool, frame) {
            Ok(converted) => converted,
            Err(err) => {
                log::warn!("像素格式转换失败: {err}");
                return;
            }
        }
    };

    let submit_us = source_frame_ref_con as usize as u64;
    let now_us = Instant::now()
        .saturating_duration_since(ctx.epoch)
        .as_micros() as u64;
    let decode_time = if submit_us > 0 {
        Duration::from_micros(now_us.saturating_sub(submit_us))
    } else {
        Duration::ZERO
    };
    if let Some(ref on_frame) = ctx.on_frame {
        on_frame(frame, decode_time);
    } else {
        *ctx.latest.lock() = Some(frame);
    }
}

pub struct Decoder {
    session: Option<CFRetained<VTDecompressionSession>>,
    format: Option<CFRetained<CMVideoFormatDescription>>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    avcc_buf: Vec<u8>,
    ctx: Box<CallbackContext>,
    async_mode: bool,
}

impl Decoder {
    pub fn new() -> Self {
        Self::create(None, false)
    }

    pub fn with_async_callback(on_frame: impl Fn(DecodedFrame, Duration) + Send + Sync + 'static) -> Self {
        Self::create(Some(Box::new(on_frame)), true)
    }

    fn create(on_frame: Option<FrameOutputFn>, async_mode: bool) -> Self {
        Self {
            session: None,
            format: None,
            sps: Vec::new(),
            pps: Vec::new(),
            avcc_buf: Vec::with_capacity(64 * 1024),
            ctx: Box::new(CallbackContext {
                epoch: Instant::now(),
                latest: Arc::new(Mutex::new(None)),
                on_frame,
                fallback: Mutex::new(TransferFallback {
                    transfer: None,
                    pool: FullRangeBufferPool::new(),
                }),
            }),
            async_mode,
        }
    }

    #[allow(dead_code)]
    pub fn latest_slot(&self) -> Arc<Mutex<Option<DecodedFrame>>> {
        self.ctx.latest.clone()
    }

    pub fn push_config(&mut self, data: &[u8]) -> Result<()> {
        let (sps, pps) = h264::extract_sps_pps_slices(data);
        let mut changed = false;
        if let Some(sps) = sps {
            if self.sps.as_slice() != sps {
                self.sps.clear();
                self.sps.extend_from_slice(sps);
                changed = true;
            }
        }
        if let Some(pps) = pps {
            if self.pps.as_slice() != pps {
                self.pps.clear();
                self.pps.extend_from_slice(pps);
                changed = true;
            }
        }
        if (changed || self.session.is_none()) && !self.sps.is_empty() && !self.pps.is_empty() {
            self.rebuild_session()?;
        }
        Ok(())
    }

    pub fn decode(&mut self, data: &[u8], pts_us: u64) -> Result<Option<DecodedFrame>> {
        if self.session.is_none() {
            let (sps, pps) = h264::extract_sps_pps_slices(data);
            if sps.is_some() || pps.is_some() {
                self.push_config(data)?;
            }
        }
        let Some(session) = self.session.clone() else {
            return Ok(None);
        };
        let Some(format) = self.format.clone() else {
            return Ok(None);
        };
        if !h264::write_sample_avcc(data, &mut self.avcc_buf) {
            return Ok(None);
        }
        let sample = make_owned_sample_buffer(&self.avcc_buf, &format, pts_us)?;
        let flags = if self.async_mode {
            VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression
        } else {
            VTDecodeFrameFlags(0)
        };
        let submit_us = Instant::now()
            .saturating_duration_since(self.ctx.epoch)
            .as_micros()
            .max(1) as usize;
        let frame_ref = submit_us as *mut c_void;
        let status = unsafe {
            session.decode_frame(&sample, flags, frame_ref, std::ptr::null_mut())
        };
        if status != 0 {
            bail!("VideoToolbox 解码失败: {status}");
        }
        if self.ctx.on_frame.is_some() {
            Ok(None)
        } else {
            Ok(self.ctx.latest.lock().take())
        }
    }

    fn teardown_session(&mut self) {
        if let Some(session) = self.session.take() {
            unsafe {
                let _ = session.wait_for_asynchronous_frames();
                session.invalidate();
            }
        }
    }

    fn rebuild_session(&mut self) -> Result<()> {
        self.teardown_session();
        let format = create_format(&self.sps, &self.pps)?;
        let session = create_vt_session(&format, &self.ctx)?;
        self.format = Some(format);
        self.session = Some(session);
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Must drain & invalidate session BEFORE `self.ctx` is dropped!
        self.teardown_session();
    }
}

pub struct HevcDecoder {
    session: Option<CFRetained<VTDecompressionSession>>,
    format: Option<CFRetained<CMVideoFormatDescription>>,
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    hvcc_buf: Vec<u8>,
    ctx: Box<CallbackContext>,
    async_mode: bool,
}

impl HevcDecoder {
    pub fn with_async_callback(
        on_frame: impl Fn(DecodedFrame, Duration) + Send + Sync + 'static,
    ) -> Self {
        Self {
            session: None,
            format: None,
            vps: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            hvcc_buf: Vec::with_capacity(64 * 1024),
            ctx: Box::new(CallbackContext {
                epoch: Instant::now(),
                latest: Arc::new(Mutex::new(None)),
                on_frame: Some(Box::new(on_frame)),
                fallback: Mutex::new(TransferFallback {
                    transfer: None,
                    pool: FullRangeBufferPool::new(),
                }),
            }),
            async_mode: true,
        }
    }

    pub fn push_config_nals(&mut self, nals: &[&[u8]]) -> Result<()> {
        let (vps, sps, pps) = h265::extract_vps_sps_pps_from_nals(nals);
        let mut changed = false;
        if let Some(vps) = vps {
            if self.vps.as_slice() != vps {
                self.vps.clear();
                self.vps.extend_from_slice(vps);
                changed = true;
            }
        }
        if let Some(sps) = sps {
            if self.sps.as_slice() != sps {
                self.sps.clear();
                self.sps.extend_from_slice(sps);
                changed = true;
            }
        }
        if let Some(pps) = pps {
            if self.pps.as_slice() != pps {
                self.pps.clear();
                self.pps.extend_from_slice(pps);
                changed = true;
            }
        }
        if (changed || self.session.is_none())
            && !self.vps.is_empty()
            && !self.sps.is_empty()
            && !self.pps.is_empty()
        {
            self.rebuild_session()?;
        }
        Ok(())
    }

    pub fn decode_nals(&mut self, nals: &[&[u8]], pts_us: u64) -> Result<()> {
        self.push_config_nals(nals)?;
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        let Some(format) = self.format.clone() else {
            return Ok(());
        };
        if !h265::write_sample_hvcc_from_nals(nals, &mut self.hvcc_buf) {
            return Ok(());
        }
        let sample = make_owned_sample_buffer(&self.hvcc_buf, &format, pts_us)?;
        let flags = if self.async_mode {
            VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression
        } else {
            VTDecodeFrameFlags(0)
        };
        let submit_us = Instant::now()
            .saturating_duration_since(self.ctx.epoch)
            .as_micros()
            .max(1) as usize;
        let frame_ref = submit_us as *mut c_void;
        let status = unsafe {
            session.decode_frame(&sample, flags, frame_ref, std::ptr::null_mut())
        };
        if status != 0 {
            bail!("VideoToolbox HEVC 解码失败: {status}");
        }
        Ok(())
    }

    fn teardown_session(&mut self) {
        if let Some(session) = self.session.take() {
            unsafe {
                let _ = session.wait_for_asynchronous_frames();
                session.invalidate();
            }
        }
    }

    fn rebuild_session(&mut self) -> Result<()> {
        self.teardown_session();
        let format = create_hevc_format(&self.vps, &self.sps, &self.pps)?;
        let session = create_vt_session(&format, &self.ctx)?;
        self.format = Some(format);
        self.session = Some(session);
        Ok(())
    }
}

impl Drop for HevcDecoder {
    fn drop(&mut self) {
        self.teardown_session();
    }
}

fn create_vt_session(
    format: &CMVideoFormatDescription,
    ctx: &CallbackContext,
) -> Result<CFRetained<VTDecompressionSession>> {
    let dest_attrs = dest_image_buffer_attrs();
    let dest_attrs_opaque = unsafe {
        &*(&*dest_attrs as *const CFDictionary<CFString, CFType>).cast::<CFDictionary>()
    };
    let callback_record = VTDecompressionOutputCallbackRecord {
        decompressionOutputCallback: Some(vt_output_callback),
        decompressionOutputRefCon: ctx as *const CallbackContext as *mut c_void,
    };
    let mut session_ptr: *mut VTDecompressionSession = std::ptr::null_mut();
    let status = unsafe {
        VTDecompressionSession::create(
            None,
            format,
            None,
            Some(dest_attrs_opaque),
            &callback_record,
            NonNull::new(&mut session_ptr).unwrap(),
        )
    };
    if status != 0 || session_ptr.is_null() {
        bail!("无法创建 VideoToolbox 解码会话: {status}");
    }
    let session = cf_from_create(session_ptr)?;
    set_realtime(&session);
    Ok(session)
}

fn convert_full_range(
    transfer: &mut Option<CFRetained<VTPixelTransferSession>>,
    pool: &mut FullRangeBufferPool,
    frame: DecodedFrame,
) -> Result<DecodedFrame> {
    let format = CVPixelBufferGetPixelFormatType(&frame.buffer.0);
    if format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange {
        return Ok(frame);
    }
    if transfer.is_none() {
        let mut ptr: *mut VTPixelTransferSession = std::ptr::null_mut();
        let status =
            unsafe { VTPixelTransferSession::create(None, NonNull::new(&mut ptr).unwrap()) };
        if status != 0 || ptr.is_null() {
            bail!("无法创建像素转换会话: {status}");
        }
        *transfer = Some(cf_from_create(ptr)?);
    }
    let dest = pool.acquire(frame.width as usize, frame.height as usize)?;
    let status = unsafe {
        transfer
            .as_ref()
            .unwrap()
            .transfer_image(&frame.buffer.0, &dest)
    };
    if status != 0 {
        bail!("像素格式转换失败: {status}");
    }
    Ok(DecodedFrame {
        width: frame.width,
        height: frame.height,
        buffer: PixelBuffer(dest),
    })
}

fn set_realtime(session: &VTDecompressionSession) {
    let boolean = CFBoolean::new(true);
    let status = unsafe {
        VTSessionSetProperty(
            session.as_ref(),
            kVTDecompressionPropertyKey_RealTime,
            Some(boolean.as_ref()),
        )
    };
    if status != 0 {
        log::warn!("无法设置解码 RealTime 属性: {status}");
    }
}

fn dest_image_buffer_attrs() -> CFRetained<CFDictionary<CFString, CFType>> {
    let format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
    let metal = CFBoolean::new(true);
    let iosurface = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
    let keys = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferIOSurfacePropertiesKey,
            kCVPixelBufferMetalCompatibilityKey,
        ]
    };
    let format_ty: &CFType = &format;
    let iosurface_ty: &CFType = &iosurface;
    let metal_ty: &CFType = metal;
    let values = [format_ty, iosurface_ty, metal_ty];
    CFDictionary::from_slices(&keys, &values)
}

fn create_full_range_pool(width: usize, height: usize) -> Result<CFRetained<CVPixelBufferPool>> {
    let format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
    let width_num = CFNumber::new_i32(width as i32);
    let height_num = CFNumber::new_i32(height as i32);
    let metal = CFBoolean::new(true);
    let iosurface = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
    let keys = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferWidthKey,
            kCVPixelBufferHeightKey,
            kCVPixelBufferIOSurfacePropertiesKey,
            kCVPixelBufferMetalCompatibilityKey,
        ]
    };
    let format_ty: &CFType = &format;
    let width_ty: &CFType = &width_num;
    let height_ty: &CFType = &height_num;
    let iosurface_ty: &CFType = &iosurface;
    let metal_ty: &CFType = metal;
    let values = [format_ty, width_ty, height_ty, iosurface_ty, metal_ty];
    let attrs = CFDictionary::from_slices(&keys, &values);
    let attrs_opaque =
        unsafe { &*(&*attrs as *const CFDictionary<CFString, CFType>).cast::<CFDictionary>() };
    let mut ptr: *mut CVPixelBufferPool = std::ptr::null_mut();
    let status = unsafe {
        CVPixelBufferPool::create(
            None,
            None,
            Some(attrs_opaque),
            NonNull::new(&mut ptr).unwrap(),
        )
    };
    if status != 0 || ptr.is_null() {
        bail!("无法创建像素缓冲池: {status}");
    }
    cf_from_create(ptr)
}

fn cf_from_create<T: Type>(ptr: *mut T) -> Result<CFRetained<T>> {
    let ptr = NonNull::new(ptr).ok_or_else(|| anyhow!("CoreFoundation 返回空指针"))?;
    Ok(unsafe { CFRetained::from_raw(ptr) })
}

fn create_hevc_format(
    vps: &[u8],
    sps: &[u8],
    pps: &[u8],
) -> Result<CFRetained<CMVideoFormatDescription>> {
    let vps_ptr = NonNull::new(vps.as_ptr() as *mut u8).ok_or_else(|| anyhow!("空 VPS"))?;
    let sps_ptr = NonNull::new(sps.as_ptr() as *mut u8).ok_or_else(|| anyhow!("空 SPS"))?;
    let pps_ptr = NonNull::new(pps.as_ptr() as *mut u8).ok_or_else(|| anyhow!("空 PPS"))?;
    let pointers = [vps_ptr, sps_ptr, pps_ptr];
    let sizes = [vps.len(), sps.len(), pps.len()];
    let mut format_ptr: *const CMFormatDescription = std::ptr::null();
    let status = unsafe {
        CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            None,
            3,
            NonNull::new(pointers.as_ptr() as *mut NonNull<u8>).unwrap(),
            NonNull::new(sizes.as_ptr() as *mut usize).unwrap(),
            4,
            None,
            NonNull::new(&mut format_ptr).unwrap(),
        )
    };
    if status != 0 || format_ptr.is_null() {
        bail!("无法创建 HEVC 格式描述: {status}");
    }
    cf_from_create(format_ptr as *mut CMVideoFormatDescription)
}

fn create_format(sps: &[u8], pps: &[u8]) -> Result<CFRetained<CMVideoFormatDescription>> {
    let sps_ptr = NonNull::new(sps.as_ptr() as *mut u8).ok_or_else(|| anyhow!("空 SPS"))?;
    let pps_ptr = NonNull::new(pps.as_ptr() as *mut u8).ok_or_else(|| anyhow!("空 PPS"))?;
    let pointers = [sps_ptr, pps_ptr];
    let sizes = [sps.len(), pps.len()];
    let mut format_ptr: *const CMFormatDescription = std::ptr::null();
    let status = unsafe {
        CMVideoFormatDescriptionCreateFromH264ParameterSets(
            None,
            2,
            NonNull::new(pointers.as_ptr() as *mut NonNull<u8>).unwrap(),
            NonNull::new(sizes.as_ptr() as *mut usize).unwrap(),
            4,
            NonNull::new(&mut format_ptr).unwrap(),
        )
    };
    if status != 0 || format_ptr.is_null() {
        bail!("无法创建 H.264 格式描述: {status}");
    }
    cf_from_create(format_ptr as *mut CMVideoFormatDescription)
}

/// Creates a `CMSampleBuffer` whose `CMBlockBuffer` owns its own copy of `avcc` bytes,
/// making it 100% safe for asynchronous VideoToolbox decompression.
fn make_owned_sample_buffer(
    avcc: &[u8],
    format: &CMVideoFormatDescription,
    pts_us: u64,
) -> Result<CFRetained<CMSampleBuffer>> {
    let mut block_ptr: *mut CMBlockBuffer = std::ptr::null_mut();
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            std::ptr::null_mut(),
            avcc.len(),
            None,
            std::ptr::null(),
            0,
            avcc.len(),
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::new(&mut block_ptr).unwrap(),
        )
    };
    if status != 0 || block_ptr.is_null() {
        bail!("无法创建 CMBlockBuffer: {status}");
    }
    let block = cf_from_create(block_ptr)?;
    let replace_status = unsafe {
        CMBlockBuffer::replace_data_bytes(
            NonNull::new(avcc.as_ptr() as *mut c_void).unwrap(),
            &block,
            0,
            avcc.len(),
        )
    };
    if replace_status != 0 {
        bail!("写入 CMBlockBuffer 失败: {replace_status}");
    }

    let timing = CMSampleTimingInfo {
        duration: unsafe { kCMTimeInvalid },
        presentationTimeStamp: unsafe { CMTime::new(pts_us as i64, 1_000_000) },
        decodeTimeStamp: unsafe { kCMTimeInvalid },
    };
    let mut sample_ptr: *mut CMSampleBuffer = std::ptr::null_mut();
    let size = avcc.len();
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            1,
            &timing,
            1,
            &size,
            NonNull::new(&mut sample_ptr).unwrap(),
        )
    };
    if status != 0 || sample_ptr.is_null() {
        bail!("无法创建 CMSampleBuffer: {status}");
    }
    cf_from_create(sample_ptr)
}
