use std::ptr::NonNull;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use objc2_core_foundation::{
    CFDictionary, CFNumber, CFRetained, CFString, CFType, Type, kCFAllocatorNull,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescription,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionSession, VTPixelTransferSession,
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

pub struct Decoder {
    session: Option<CFRetained<VTDecompressionSession>>,
    format: Option<CFRetained<CMVideoFormatDescription>>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    transfer: Option<CFRetained<VTPixelTransferSession>>,
    latest: Arc<Mutex<Option<DecodedFrame>>>,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            session: None,
            format: None,
            sps: Vec::new(),
            pps: Vec::new(),
            transfer: None,
            latest: Arc::new(Mutex::new(None)),
        }
    }

    pub fn latest_slot(&self) -> Arc<Mutex<Option<DecodedFrame>>> {
        self.latest.clone()
    }

    pub fn push_config(&mut self, data: &[u8]) -> Result<()> {
        let (sps, pps) = h264::extract_sps_pps(data);
        if let Some(sps) = sps {
            self.sps = sps;
        }
        if let Some(pps) = pps {
            self.pps = pps;
        }
        if !self.sps.is_empty() && !self.pps.is_empty() {
            self.rebuild_session()?;
        }
        Ok(())
    }

    pub fn decode(&mut self, data: &[u8], pts_us: u64) -> Result<()> {
        if self.session.is_none() {
            let (sps, pps) = h264::extract_sps_pps(data);
            if sps.is_some() || pps.is_some() {
                self.push_config(data)?;
            }
        }
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        let Some(format) = self.format.clone() else {
            return Ok(());
        };
        let nals = h264::sample_nals(data);
        if nals.is_empty() {
            return Ok(());
        }
        let refs: Vec<&[u8]> = nals.iter().map(|n| n.as_slice()).collect();
        let avcc = h264::to_avcc(&refs);
        let sample = make_sample_buffer(&avcc, &format, pts_us)?;
        let latest = self.latest.clone();
        let handler = RcBlock::new(
            move |status: i32,
                  _flags: VTDecodeInfoFlags,
                  image: *mut objc2_core_video::CVImageBuffer,
                  _pts: CMTime,
                  _dur: CMTime| {
                if status != 0 || image.is_null() {
                    return;
                }
                let Some(ptr) = NonNull::new(image as *mut CVPixelBuffer) else {
                    return;
                };
                let buffer = unsafe { CFRetained::retain(ptr) };
                *latest.lock() = Some(DecodedFrame {
                    width: CVPixelBufferGetWidth(&buffer) as u32,
                    height: CVPixelBufferGetHeight(&buffer) as u32,
                    buffer: PixelBuffer(buffer),
                });
            },
        );
        let status = unsafe {
            session.decode_frame_with_output_handler(
                &sample,
                VTDecodeFrameFlags(0),
                std::ptr::null_mut(),
                &*handler as *const _ as *mut _,
            )
        };
        if status != 0 {
            bail!("VideoToolbox 解码失败: {status}");
        }
        let frame = self.latest.lock().take();
        if let Some(frame) = frame {
            let converted = self.ensure_full_range(frame)?;
            *self.latest.lock() = Some(converted);
        }
        Ok(())
    }

    fn rebuild_session(&mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            unsafe { session.invalidate() };
        }
        let format = create_format(&self.sps, &self.pps)?;
        let mut session_ptr: *mut VTDecompressionSession = std::ptr::null_mut();
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &format,
                None,
                None,
                std::ptr::null(),
                NonNull::new(&mut session_ptr).unwrap(),
            )
        };
        if status != 0 || session_ptr.is_null() {
            bail!("无法创建 VideoToolbox 解码会话: {status}");
        }
        self.format = Some(format);
        self.session = Some(cf_from_create(session_ptr)?);
        Ok(())
    }

    fn ensure_full_range(&mut self, frame: DecodedFrame) -> Result<DecodedFrame> {
        convert_full_range(&mut self.transfer, frame)
    }
}

fn convert_full_range(
    transfer: &mut Option<CFRetained<VTPixelTransferSession>>,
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
    let dest = create_full_range_buffer(frame.width as usize, frame.height as usize)?;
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

impl Drop for Decoder {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            unsafe { session.invalidate() };
        }
        if let Some(transfer) = self.transfer.take() {
            unsafe { transfer.invalidate() };
        }
    }
}

pub struct HevcDecoder {
    session: Option<CFRetained<VTDecompressionSession>>,
    format: Option<CFRetained<CMVideoFormatDescription>>,
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    transfer: Option<CFRetained<VTPixelTransferSession>>,
    latest: Arc<Mutex<Option<DecodedFrame>>>,
}

impl HevcDecoder {
    pub fn new() -> Self {
        Self {
            session: None,
            format: None,
            vps: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            transfer: None,
            latest: Arc::new(Mutex::new(None)),
        }
    }

    pub fn latest_slot(&self) -> Arc<Mutex<Option<DecodedFrame>>> {
        self.latest.clone()
    }

    pub fn push_config(&mut self, data: &[u8]) -> Result<()> {
        let (vps, sps, pps) = h265::extract_vps_sps_pps(data);
        let mut changed = false;
        if let Some(vps) = vps {
            if self.vps != vps {
                self.vps = vps;
                changed = true;
            }
        }
        if let Some(sps) = sps {
            if self.sps != sps {
                self.sps = sps;
                changed = true;
            }
        }
        if let Some(pps) = pps {
            if self.pps != pps {
                self.pps = pps;
                changed = true;
            }
        }
        if changed && !self.vps.is_empty() && !self.sps.is_empty() && !self.pps.is_empty() {
            self.rebuild_session()?;
        }
        Ok(())
    }

    pub fn decode(&mut self, data: &[u8], pts_us: u64) -> Result<()> {
        self.push_config(data)?;
        let Some(session) = self.session.clone() else {
            return Ok(());
        };
        let Some(format) = self.format.clone() else {
            return Ok(());
        };
        let nals = h265::sample_nals(data);
        if nals.is_empty() {
            return Ok(());
        }
        let refs: Vec<&[u8]> = nals.iter().map(|n| n.as_slice()).collect();
        let hvcc = h264::to_avcc(&refs);
        let sample = make_sample_buffer(&hvcc, &format, pts_us)?;
        let latest = self.latest.clone();
        let handler = RcBlock::new(
            move |status: i32,
                  _flags: VTDecodeInfoFlags,
                  image: *mut objc2_core_video::CVImageBuffer,
                  _pts: CMTime,
                  _dur: CMTime| {
                if status != 0 || image.is_null() {
                    return;
                }
                let Some(ptr) = NonNull::new(image as *mut CVPixelBuffer) else {
                    return;
                };
                let buffer = unsafe { CFRetained::retain(ptr) };
                *latest.lock() = Some(DecodedFrame {
                    width: CVPixelBufferGetWidth(&buffer) as u32,
                    height: CVPixelBufferGetHeight(&buffer) as u32,
                    buffer: PixelBuffer(buffer),
                });
            },
        );
        let status = unsafe {
            session.decode_frame_with_output_handler(
                &sample,
                VTDecodeFrameFlags(0),
                std::ptr::null_mut(),
                &*handler as *const _ as *mut _,
            )
        };
        if status != 0 {
            bail!("VideoToolbox HEVC 解码失败: {status}");
        }
        let frame = self.latest.lock().take();
        if let Some(frame) = frame {
            let converted = convert_full_range(&mut self.transfer, frame)?;
            *self.latest.lock() = Some(converted);
        }
        Ok(())
    }

    fn rebuild_session(&mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            unsafe { session.invalidate() };
        }
        let format = create_hevc_format(&self.vps, &self.sps, &self.pps)?;
        let mut session_ptr: *mut VTDecompressionSession = std::ptr::null_mut();
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &format,
                None,
                None,
                std::ptr::null(),
                NonNull::new(&mut session_ptr).unwrap(),
            )
        };
        if status != 0 || session_ptr.is_null() {
            bail!("无法创建 HEVC 解码会话: {status}");
        }
        self.format = Some(format);
        self.session = Some(cf_from_create(session_ptr)?);
        Ok(())
    }
}

impl Drop for HevcDecoder {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            unsafe { session.invalidate() };
        }
        if let Some(transfer) = self.transfer.take() {
            unsafe { transfer.invalidate() };
        }
    }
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

fn make_sample_buffer(
    avcc: &[u8],
    format: &CMVideoFormatDescription,
    pts_us: u64,
) -> Result<CFRetained<CMSampleBuffer>> {
    let mut block_ptr: *mut CMBlockBuffer = std::ptr::null_mut();
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            avcc.as_ptr() as *mut _,
            avcc.len(),
            unsafe { kCFAllocatorNull },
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
    let mut sample_ptr: *mut CMSampleBuffer = std::ptr::null_mut();
    let size = avcc.len();
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            0,
            std::ptr::null(),
            1,
            &size,
            NonNull::new(&mut sample_ptr).unwrap(),
        )
    };
    let _ = pts_us;
    if status != 0 || sample_ptr.is_null() {
        bail!("无法创建 CMSampleBuffer: {status}");
    }
    cf_from_create(sample_ptr)
}

fn create_full_range_buffer(width: usize, height: usize) -> Result<CFRetained<CVPixelBuffer>> {
    let format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
    let metal = CFNumber::new_i32(1);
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
    let metal_ty: &CFType = &metal;
    let values = [format_ty, iosurface_ty, metal_ty];
    let attrs = CFDictionary::from_slices(&keys, &values);
    let mut ptr: *mut CVPixelBuffer = std::ptr::null_mut();
    let attrs_opaque =
        unsafe { &*(&*attrs as *const CFDictionary<CFString, CFType>).cast::<CFDictionary>() };
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            width,
            height,
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            Some(attrs_opaque),
            NonNull::new(&mut ptr).unwrap(),
        )
    };
    if status != 0 || ptr.is_null() {
        bail!("无法创建目标像素缓冲: {status}");
    }
    cf_from_create(ptr)
}
