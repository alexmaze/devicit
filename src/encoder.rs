use std::ptr::NonNull;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime, CMTimeRoundingMethod,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMSampleAttachmentKey_NotSync,
    kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::CVPixelBuffer;
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame,
};
use parking_lot::Mutex;

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub pts_us: u64,
    pub key: bool,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

pub struct VideoEncoder {
    session: CFRetained<VTCompressionSession>,
    pending: Arc<Mutex<Vec<EncodedFrame>>>,
}

impl VideoEncoder {
    pub fn new(width: u32, height: u32, bit_rate: u32) -> Result<Self> {
        if width == 0 || height == 0 {
            bail!("编码尺寸无效");
        }
        let mut session_ptr: *mut VTCompressionSession = std::ptr::null_mut();
        let status = unsafe {
            VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                kCMVideoCodecType_H264,
                None,
                None,
                None,
                None,
                std::ptr::null_mut(),
                NonNull::new(&mut session_ptr).unwrap(),
            )
        };
        if status != 0 || session_ptr.is_null() {
            bail!("无法创建 VideoToolbox 编码会话: {status}");
        }
        let session = cf_from_create(session_ptr)?;
        set_bool(
            &session,
            unsafe { kVTCompressionPropertyKey_RealTime },
            true,
        )?;
        set_bool(
            &session,
            unsafe { kVTCompressionPropertyKey_AllowFrameReordering },
            false,
        )?;
        set_i32(
            &session,
            unsafe { kVTCompressionPropertyKey_AverageBitRate },
            bit_rate.max(1_000_000) as i32,
        )?;
        set_i32(
            &session,
            unsafe { kVTCompressionPropertyKey_MaxKeyFrameInterval },
            60,
        )?;
        let prepare = unsafe { session.prepare_to_encode_frames() };
        if prepare != 0 {
            log::warn!("prepare_to_encode_frames: {prepare}");
        }
        Ok(Self {
            session,
            pending: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub fn encode(
        &mut self,
        buffer: &CVPixelBuffer,
        pts_us: u64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        let pts = unsafe { CMTime::new(pts_us as i64, 1_000_000) };
        let duration = unsafe { CMTime::new(33_333, 1_000_000) };
        let props = if force_keyframe {
            Some(force_keyframe_dict())
        } else {
            None
        };
        let props_ref = props.as_ref().map(|d| unsafe {
            &*(&**d as *const CFDictionary<CFString, CFType>).cast::<CFDictionary>()
        });

        let pending = self.pending.clone();
        let handler = RcBlock::new(
            move |status: i32, flags: VTEncodeInfoFlags, sample: *mut CMSampleBuffer| {
                if status != 0 || sample.is_null() {
                    return;
                }
                if flags.contains(VTEncodeInfoFlags::FrameDropped) {
                    return;
                }
                let Some(ptr) = NonNull::new(sample) else {
                    return;
                };
                let sample = unsafe { CFRetained::retain(ptr) };
                match extract_encoded_frame(&sample) {
                    Ok(frame) => pending.lock().push(frame),
                    Err(err) => log::warn!("encode output: {err}"),
                }
            },
        );

        let status = unsafe {
            self.session.encode_frame_with_output_handler(
                buffer,
                pts,
                duration,
                props_ref,
                std::ptr::null_mut(),
                &*handler as *const _ as *mut _,
            )
        };
        if status != 0 {
            bail!("VideoToolbox 编码失败: {status}");
        }
        let complete = unsafe { self.session.complete_frames(pts) };
        if complete != 0 {
            bail!("VideoToolbox 完成编码失败: {complete}");
        }
        Ok(self.pending.lock().drain(..).collect())
    }

    pub fn finish(&mut self) -> Result<Vec<EncodedFrame>> {
        let status = unsafe { self.session.complete_frames(kCMTimeInvalid) };
        if status != 0 {
            bail!("VideoToolbox 刷新编码失败: {status}");
        }
        Ok(self.pending.lock().drain(..).collect())
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        unsafe { self.session.invalidate() };
    }
}

fn extract_encoded_frame(sample: &CMSampleBuffer) -> Result<EncodedFrame> {
    let data = copy_sample_bytes(sample)?;
    let pts = unsafe { sample.presentation_time_stamp() };
    let scaled = unsafe { pts.convert_scale(1_000_000, CMTimeRoundingMethod::Default) };
    let pts_us = {
        let value = scaled.value;
        value.max(0) as u64
    };
    let key = sample_is_keyframe(sample);
    let (sps, pps) = extract_sps_pps(sample);
    Ok(EncodedFrame {
        data,
        pts_us,
        key,
        sps,
        pps,
    })
}

fn copy_sample_bytes(sample: &CMSampleBuffer) -> Result<Vec<u8>> {
    let block = unsafe { sample.data_buffer() }.ok_or_else(|| anyhow!("编码输出缺少数据"))?;
    let len = unsafe { block.data_length() };
    if len == 0 {
        bail!("编码输出为空");
    }
    let mut data = vec![0u8; len];
    let dest = NonNull::new(data.as_mut_ptr() as *mut _).ok_or_else(|| anyhow!("空输出缓冲"))?;
    let status = unsafe { block.copy_data_bytes(0, len, dest) };
    if status != 0 {
        bail!("读取编码输出失败: {status}");
    }
    Ok(data)
}

fn sample_is_keyframe(sample: &CMSampleBuffer) -> bool {
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
        return true;
    };
    if attachments.is_empty() {
        return true;
    }
    let typed = unsafe { attachments.cast_unchecked::<CFDictionary>() };
    let Some(dict) = typed.get(0) else {
        return true;
    };
    let dict = unsafe { dict.cast_unchecked::<CFString, CFType>() };
    match dict.get(unsafe { kCMSampleAttachmentKey_NotSync }) {
        Some(value) => value
            .downcast_ref::<CFBoolean>()
            .map(|b| !b.as_bool())
            .unwrap_or(true),
        None => true,
    }
}

fn extract_sps_pps(sample: &CMSampleBuffer) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let Some(format) = (unsafe { sample.format_description() }) else {
        return (None, None);
    };
    (parameter_set(&format, 0), parameter_set(&format, 1))
}

fn parameter_set(format: &CMFormatDescription, index: usize) -> Option<Vec<u8>> {
    let mut ptr: *const u8 = std::ptr::null();
    let mut size = 0usize;
    let mut count = 0usize;
    let mut nal_len = 0;
    let status = unsafe {
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format,
            index,
            &mut ptr,
            &mut size,
            &mut count,
            &mut nal_len,
        )
    };
    if status != 0 || ptr.is_null() || size == 0 {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec())
}

fn force_keyframe_dict() -> CFRetained<CFDictionary<CFString, CFType>> {
    let key = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
    let value = CFBoolean::new(true);
    let value_ty: &CFType = value;
    CFDictionary::from_slices(&[key], &[value_ty])
}

fn set_bool(session: &VTCompressionSession, key: &CFString, value: bool) -> Result<()> {
    let boolean = CFBoolean::new(value);
    let status = unsafe { VTSessionSetProperty(session.as_ref(), key, Some(boolean.as_ref())) };
    if status != 0 {
        bail!("设置编码属性失败: {status}");
    }
    Ok(())
}

fn set_i32(session: &VTCompressionSession, key: &CFString, value: i32) -> Result<()> {
    let number = CFNumber::new_i32(value);
    let status = unsafe { VTSessionSetProperty(session.as_ref(), key, Some(number.as_ref())) };
    if status != 0 {
        bail!("设置编码属性失败: {status}");
    }
    Ok(())
}

fn cf_from_create<T: objc2_core_foundation::Type>(ptr: *mut T) -> Result<CFRetained<T>> {
    let ptr = NonNull::new(ptr).ok_or_else(|| anyhow!("CoreFoundation 返回空指针"))?;
    Ok(unsafe { CFRetained::from_raw(ptr) })
}
