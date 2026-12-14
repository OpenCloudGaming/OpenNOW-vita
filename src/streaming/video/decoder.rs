// Adapted from green-vita (MPL-2.0, https://github.com/Day-OS/green-vita)

use super::{DecoderConfig, VideoPixelFormat, VideoTextureTarget};
#[cfg(not(target_os = "vita"))]
use anyhow::Result;

#[cfg(target_os = "vita")]
mod vita {
    use super::super::AU_PTS_STEP;
    use super::super::memory::{CdramBlock, release_reserved_decoder_cdram};
    use super::{DecoderConfig, VideoPixelFormat, VideoTextureTarget};
    use anyhow::{Context, Result, bail};
    use std::os::raw::c_void;
    use vitasdk_sys::*;

    use super::super::AVCDEC_NUM_REF_FRAMES;

    const INTERNAL_CODEC_CONFIG: i32 = 2;
    const AVCDEC_MODE_EXTENDED: i32 = 0x80;
    const CODEC_MEMORY_ALIGNMENT: u32 = 1024 * 1024;
    const CODEC_VADDR_ALIGNMENT: u32 = 256 * 1024;

    // lives in SceVideodecLowDelayUser, not SceVideodecUser; the SDK stub resolves to NULL and
    // crashes. build.rs assembles vita-stubs/ under a renamed symbol (turbo-green-vita/vita-moonlight)
    unsafe extern "C" {
        #[link_name = "sceAvcdecSetLowDelayModeNongameapp_ld"]
        fn sceAvcdecSetLowDelayModeNongameapp(codec_type: SceVideodecType, mode: i32) -> i32;
    }
    const AVCDEC_DELAY_MODE_LOW: i32 = 0;

    #[link(name = "SceAvcodec_stub", kind = "static")]
    unsafe extern "C" {
        fn sceVideodecSetConfigInternal(codec_type: SceVideodecType, config: i32) -> i32;
        fn sceAvcdecSetDecodeMode(codec_type: SceVideodecType, mode: i32) -> i32;
        fn sceVideodecQueryMemSizeInternal(
            codec_type: SceVideodecType,
            query: *mut SceVideodecQueryInitInfo,
            size: *mut u32,
        ) -> i32;
        fn sceVideodecInitLibraryWithUnmapMemInternal(
            codec_type: SceVideodecType,
            control: *mut SceVideodecCtrl,
            query: *mut SceVideodecQueryInitInfo,
        ) -> i32;
        fn sceAvcdecQueryDecoderMemSizeInternal(
            codec_type: SceVideodecType,
            query: *mut SceAvcdecQueryDecoderInfo,
            decoder_info: *mut SceAvcdecDecoderInfo,
        ) -> i32;
        fn sceAvcdecCreateDecoderInternal(
            codec_type: SceVideodecType,
            decoder: *mut SceAvcdecCtrl,
            query: *mut SceAvcdecQueryDecoderInfo,
        ) -> i32;
        fn sceAvcdecDecodeAuInternal(
            decoder: *mut SceAvcdecCtrl,
            au: *mut SceAvcdecAu,
            picture_state: *mut i32,
        ) -> i32;
        fn sceAvcdecDecodeGetPictureWithWorkPictureInternal(
            decoder: *mut SceAvcdecCtrl,
            pictures: *mut SceAvcdecArrayPicture,
            work_pictures: *mut SceAvcdecArrayPicture,
            picture_state: *mut i32,
        ) -> i32;
    }

    #[link(name = "SceCodecEngine_stub", kind = "static")]
    unsafe extern "C" {
        fn sceCodecEngineOpenUnmapMemBlock(ptr: *mut c_void, size: u32) -> SceUID;
        fn sceCodecEngineCloseUnmapMemBlock(uid: SceUID) -> i32;
        fn sceCodecEngineAllocMemoryFromUnmapMemBlock(
            uid: SceUID,
            size: u32,
            alignment: u32,
        ) -> SceUIntVAddr;
        fn sceCodecEngineFreeMemoryFromUnmapMemBlock(uid: SceUID, address: SceUIntVAddr) -> i32;
    }

    #[repr(C)]
    // Native 32-bit ABI used by the internal AVCDEC library.
    struct SceVideodecCtrl {
        mem_buf: SceAvcdecBuf,
        mem_uid: SceUID,
        va_context: SceUIntVAddr,
        context_size: u32,
    }
    #[cfg(target_pointer_width = "32")]
    const _: () = assert!(size_of::<SceVideodecCtrl>() == 20);

    struct CodecEngineMemory {
        _block: CdramBlock,
        unmap_uid: SceUID,
        vaddr: SceUIntVAddr,
    }

    impl CodecEngineMemory {
        unsafe fn allocate(size: u32) -> Result<Self> {
            if size == 0 || size > 64 * 1024 * 1024 {
                bail!("invalid internal codec memory size: {size}");
            }
            let block = CdramBlock::allocate_phycont("opennow_avcdec_codec", size)?;
            if (block.ptr as usize) % CODEC_MEMORY_ALIGNMENT as usize != 0 {
                bail!("codec PHYCONT base is not 1 MiB aligned");
            }
            let block_size = block.capacity();
            let vaddr_size = size;
            let unmap_uid =
                unsafe { sceCodecEngineOpenUnmapMemBlock(block.ptr.cast(), block_size) };
            if unmap_uid <= 0 {
                bail!("sceCodecEngineOpenUnmapMemBlock failed: {unmap_uid:#x}");
            }

            let vaddr = unsafe {
                sceCodecEngineAllocMemoryFromUnmapMemBlock(
                    unmap_uid,
                    vaddr_size,
                    CODEC_VADDR_ALIGNMENT,
                )
            };
            if vaddr == 0 {
                unsafe { sceCodecEngineCloseUnmapMemBlock(unmap_uid) };
                bail!("sceCodecEngineAllocMemoryFromUnmapMemBlock failed");
            }

            Ok(Self {
                _block: block,
                unmap_uid,
                vaddr,
            })
        }
    }

    impl Drop for CodecEngineMemory {
        fn drop(&mut self) {
            unsafe {
                sceCodecEngineFreeMemoryFromUnmapMemBlock(self.unmap_uid, self.vaddr);
                sceCodecEngineCloseUnmapMemBlock(self.unmap_uid);
            }
        }
    }

    enum LibraryBackend {
        Internal { _codec_memory: CodecEngineMemory },
        Public,
    }

    struct AvcdecLibrary {
        module_loaded: bool,
        backend: LibraryBackend,
    }

    impl AvcdecLibrary {
        fn uses_internal(&self) -> bool {
            matches!(self.backend, LibraryBackend::Internal { .. })
        }

        fn load_module() -> Result<bool> {
            unsafe {
                let loaded_before = sceSysmoduleIsLoaded(SCE_SYSMODULE_AVCDEC);
                let ret = sceSysmoduleLoadModule(SCE_SYSMODULE_AVCDEC);
                // 0 is SCE_SYSMODULE_LOADED (success). Negative codes indicate errors,
                // but some firmware versions / sysmodule states return 0x805a1000 or 0xc05a1000
                // (module already resident / invalid value / built-in). In those cases we continue.
                let ret_u32 = ret as u32;
                if ret >= 0 {
                    Ok(true)
                } else if ret_u32 == SCE_SYSMODULE_ERROR_INVALID_VALUE || ret_u32 == 0xc05a1000 {
                    eprintln!(
                        "sceSysmoduleLoadModule(SCE_SYSMODULE_AVCDEC) returned {ret:#x}; continuing with SceVideodec imports; is_loaded_before={loaded_before:#x}",
                    );
                    Ok(false)
                } else {
                    eprintln!(
                        "sceSysmoduleLoadModule(SCE_SYSMODULE_AVCDEC) failed with {ret:#x} (is_loaded_before={loaded_before:#x}); continuing with SceVideodec imports anyway",
                    );
                    Ok(false)
                }
            }
        }

        fn hw_avc_init_info(width: u32, height: u32) -> SceVideodecQueryInitInfoHwAvcdec {
            SceVideodecQueryInitInfoHwAvcdec {
                size: size_of::<SceVideodecQueryInitInfoHwAvcdec>() as u32,
                horizontal: width,
                vertical: height,
                numOfRefFrames: AVCDEC_NUM_REF_FRAMES,
                numOfStreams: 1,
            }
        }

        unsafe fn try_initialize_internal(width: u32, height: u32) -> Result<CodecEngineMemory> {
            let mut init_info: SceVideodecQueryInitInfo = unsafe { std::mem::zeroed() };
            init_info.hwAvc = Self::hw_avc_init_info(width, height);

            let config_ret = unsafe {
                sceVideodecSetConfigInternal(SCE_VIDEODEC_TYPE_HW_AVCDEC, INTERNAL_CODEC_CONFIG)
            };
            if config_ret < 0 {
                bail!("sceVideodecSetConfigInternal failed: {config_ret:#x}");
            }
            let mode_ret = unsafe {
                sceAvcdecSetDecodeMode(SCE_VIDEODEC_TYPE_HW_AVCDEC, AVCDEC_MODE_EXTENDED)
            };
            if mode_ret < 0 {
                bail!("sceAvcdecSetDecodeMode failed: {mode_ret:#x}");
            }
            // shrinks the decoder's reorder queue so pictures come out without buffering several AUs
            let low_delay_ret = unsafe {
                sceAvcdecSetLowDelayModeNongameapp(
                    SCE_VIDEODEC_TYPE_HW_AVCDEC,
                    AVCDEC_DELAY_MODE_LOW,
                )
            };
            if low_delay_ret < 0 {
                eprintln!(
                    "sceAvcdecSetLowDelayModeNongameapp failed: {low_delay_ret:#x}; continuing"
                );
            }

            let mut codec_size = 0;
            let query_ret = unsafe {
                sceVideodecQueryMemSizeInternal(
                    SCE_VIDEODEC_TYPE_HW_AVCDEC,
                    &mut init_info,
                    &mut codec_size,
                )
            };
            if query_ret < 0 || codec_size == 0 {
                bail!("sceVideodecQueryMemSizeInternal failed: {query_ret:#x}, size={codec_size}");
            }

            release_reserved_decoder_cdram();
            let codec_memory = unsafe { CodecEngineMemory::allocate(codec_size)? };
            let mut control: SceVideodecCtrl = unsafe { std::mem::zeroed() };
            control.va_context = codec_memory.vaddr;
            control.context_size = codec_size;

            let ret = unsafe {
                sceVideodecInitLibraryWithUnmapMemInternal(
                    SCE_VIDEODEC_TYPE_HW_AVCDEC,
                    &mut control,
                    &mut init_info,
                )
            };
            if ret < 0 {
                bail!("sceVideodecInitLibraryWithUnmapMemInternal failed: {ret:#x}");
            }

            Ok(codec_memory)
        }

        unsafe fn initialize_public(width: u32, height: u32) -> Result<()> {
            let init_info = Self::hw_avc_init_info(width, height);
            let ret = unsafe { sceVideodecInitLibrary(SCE_VIDEODEC_TYPE_HW_AVCDEC, &init_info) };
            if ret < 0 {
                bail!("sceVideodecInitLibrary failed: {ret:#x}");
            }
            Ok(())
        }

        fn initialize(width: u32, height: u32) -> Result<Self> {
            let module_loaded = Self::load_module()?;

            match unsafe { Self::try_initialize_internal(width, height) } {
                Ok(codec_memory) => {
                    eprintln!("AVCDEC backend: internal (DecodeAuInternal)");
                    Ok(Self {
                        module_loaded,
                        backend: LibraryBackend::Internal {
                            _codec_memory: codec_memory,
                        },
                    })
                }
                Err(internal_error) => {
                    eprintln!(
                        "AVCDEC internal init failed ({internal_error:#}); falling back to public InitLibrary"
                    );
                    unsafe {
                        sceVideodecTermLibrary(SCE_VIDEODEC_TYPE_HW_AVCDEC);
                    }
                    match unsafe { Self::initialize_public(width, height) } {
                        Ok(()) => {
                            eprintln!("AVCDEC backend: public (sceAvcdecDecode)");
                            Ok(Self {
                                module_loaded,
                                backend: LibraryBackend::Public,
                            })
                        }
                        Err(public_error) => {
                            if module_loaded {
                                unsafe {
                                    sceSysmoduleUnloadModule(SCE_SYSMODULE_AVCDEC);
                                }
                            }
                            Err(public_error).context(format!(
                                "public fallback also failed after internal error: {internal_error:#}"
                            ))
                        }
                    }
                }
            }
        }
    }

    impl Drop for AvcdecLibrary {
        fn drop(&mut self) {
            unsafe {
                sceVideodecTermLibrary(SCE_VIDEODEC_TYPE_HW_AVCDEC);
                if self.module_loaded {
                    sceSysmoduleUnloadModule(SCE_SYSMODULE_AVCDEC);
                }
            }
        }
    }

    struct AvcdecDecoder {
        ctrl: SceAvcdecCtrl,
    }

    impl Drop for AvcdecDecoder {
        fn drop(&mut self) {
            unsafe {
                sceAvcdecDeleteDecoder(&mut self.ctrl);
            }
        }
    }

    /// Zeroed tail after each AU so the hardware bitstream reader never runs past our buffer.
    const AU_PAD_BYTES: usize = 64;
    /// Turn off if empty-AU pulls misbehave on some firmware.
    const ENABLE_EMPTY_AU_PULL: bool = true;

    fn padded(access_unit: &[u8], mut buf: Vec<u8>) -> Vec<u8> {
        buf.clear();
        buf.reserve(access_unit.len() + AU_PAD_BYTES);
        buf.extend_from_slice(access_unit);
        buf.resize(access_unit.len() + AU_PAD_BYTES, 0);
        buf
    }

    pub struct HwVideoDecoder {
        decoder: AvcdecDecoder,
        _frame_memory: CdramBlock,
        _library: AvcdecLibrary,
        uses_internal: bool,
        /// Padded copy of the pending AU and its real length (public backend).
        pending_public_au: Option<(Vec<u8>, usize)>,
        /// Reusable AU copy with AU_PAD_BYTES zeroed tail (internal backend).
        pad_buf: Vec<u8>,
        /// The public backend has returned a picture, so an empty-AU pull can find one buffered.
        ever_output: bool,
        width: u32,
        height: u32,
        decoder_timeout: i32,
        next_au_seq: u64,
    }

    impl HwVideoDecoder {
        pub fn new(config: DecoderConfig) -> Result<Self> {
            unsafe {
                let library = AvcdecLibrary::initialize(config.decode_width, config.decode_height)?;
                let uses_internal = library.uses_internal();

                let mut query = SceAvcdecQueryDecoderInfo {
                    horizontal: config.decode_width,
                    vertical: config.decode_height,
                    numOfRefFrames: AVCDEC_NUM_REF_FRAMES,
                };
                let mut decoder_info = SceAvcdecDecoderInfo { frameMemSize: 0 };
                let ret = if uses_internal {
                    sceAvcdecQueryDecoderMemSizeInternal(
                        SCE_VIDEODEC_TYPE_HW_AVCDEC,
                        &mut query,
                        &mut decoder_info,
                    )
                } else {
                    sceAvcdecQueryDecoderMemSize(
                        SCE_VIDEODEC_TYPE_HW_AVCDEC,
                        &query,
                        &mut decoder_info,
                    )
                };
                if ret < 0 {
                    bail!(
                        "{} failed: {ret:#x}",
                        if uses_internal {
                            "sceAvcdecQueryDecoderMemSizeInternal"
                        } else {
                            "sceAvcdecQueryDecoderMemSize"
                        }
                    );
                }
                release_reserved_decoder_cdram();
                if decoder_info.frameMemSize == 0 || decoder_info.frameMemSize > 64 * 1024 * 1024 {
                    bail!(
                        "invalid AVCDEC frame memory size: {}",
                        decoder_info.frameMemSize
                    );
                }
                let frame_memory = if uses_internal {
                    CdramBlock::allocate_phycont(
                        "opennow_hw_video_frame",
                        decoder_info.frameMemSize,
                    )?
                } else {
                    CdramBlock::allocate_with_alignments(
                        "opennow_hw_video_frame",
                        decoder_info.frameMemSize,
                        CODEC_MEMORY_ALIGNMENT,
                        256 * 1024,
                    )?
                };
                let mut decoder_control = SceAvcdecCtrl {
                    handle: 0,
                    frameBuf: SceAvcdecBuf {
                        pBuf: frame_memory.ptr.cast(),
                        size: if uses_internal {
                            frame_memory.capacity()
                        } else {
                            decoder_info.frameMemSize
                        },
                    },
                };
                let ret = if uses_internal {
                    sceAvcdecCreateDecoderInternal(
                        SCE_VIDEODEC_TYPE_HW_AVCDEC,
                        &mut decoder_control,
                        &mut query,
                    )
                } else {
                    sceAvcdecCreateDecoder(
                        SCE_VIDEODEC_TYPE_HW_AVCDEC,
                        &mut decoder_control,
                        &query,
                    )
                };
                if ret < 0 {
                    bail!(
                        "{} failed: {ret:#x}",
                        if uses_internal {
                            "sceAvcdecCreateDecoderInternal"
                        } else {
                            "sceAvcdecCreateDecoder"
                        }
                    );
                }

                Ok(Self {
                    decoder: AvcdecDecoder {
                        ctrl: decoder_control,
                    },
                    _frame_memory: frame_memory,
                    _library: library,
                    uses_internal,
                    pending_public_au: None,
                    pad_buf: Vec::new(),
                    ever_output: false,
                    width: config.output_width,
                    height: config.output_height,
                    decoder_timeout: 0,
                    next_au_seq: 0,
                })
            }
        }

        pub fn submitted_sequence(&self) -> u64 {
            self.next_au_seq
        }

        pub fn submit_access_unit(&mut self, access_unit: &[u8]) -> Result<()> {
            self.next_au_seq = self.next_au_seq.saturating_add(1);
            if !self.uses_internal {
                self.pending_public_au = Some((padded(access_unit, Vec::new()), access_unit.len()));
                return Ok(());
            }
            self.pad_buf = padded(access_unit, std::mem::take(&mut self.pad_buf));

            unsafe {
                let input_pts = self.next_au_seq.saturating_mul(AU_PTS_STEP);
                let mut au = SceAvcdecAu {
                    pts: SceVideodecTimeStamp {
                        upper: (input_pts >> 32) as u32,
                        lower: input_pts as u32,
                    },
                    dts: SceVideodecTimeStamp {
                        upper: (input_pts >> 32) as u32,
                        lower: input_pts as u32,
                    },
                    es: SceAvcdecBuf {
                        pBuf: self.pad_buf.as_ptr() as *mut c_void,
                        size: access_unit.len() as u32,
                    },
                };
                let ret = sceAvcdecDecodeAuInternal(
                    &mut self.decoder.ctrl,
                    &mut au,
                    &mut self.decoder_timeout,
                );
                if ret < 0 {
                    bail!("sceAvcdecDecodeAuInternal failed: {ret:#x}");
                }
                Ok(())
            }
        }

        pub fn get_picture(
            &mut self,
            direct_target: VideoTextureTarget,
            format: VideoPixelFormat,
        ) -> Result<Option<u64>> {
            if self.uses_internal {
                self.get_picture_internal(direct_target, format)
            } else {
                self.get_picture_public(direct_target, format)
            }
        }

        fn picture_layout(
            &self,
            direct_target: VideoTextureTarget,
            format: VideoPixelFormat,
        ) -> Result<(u32, u32, *mut u8)> {
            let output_ptr = direct_target.ptr as *mut u8;
            let output_capacity = direct_target.capacity;
            let (pixel_type, output_pitch, required_capacity) = match format {
                VideoPixelFormat::Bgr565 => (
                    SCE_AVCDEC_PIXELFORMAT_RGBA565 as u32,
                    direct_target.pitch / 2,
                    (direct_target.pitch / 2).saturating_mul(self.height) * 2,
                ),
                VideoPixelFormat::Iyuv => (
                    SCE_AVCDEC_PIXELFORMAT_YUV420_RASTER as u32,
                    direct_target.pitch,
                    direct_target
                        .pitch
                        .saturating_mul(self.height)
                        .saturating_mul(3)
                        / 2,
                ),
                VideoPixelFormat::Nv12 => (
                    SCE_AVCDEC_PIXELFORMAT_YUV420_PACKED_RASTER as u32,
                    direct_target.pitch,
                    direct_target
                        .pitch
                        .saturating_mul(self.height)
                        .saturating_mul(3)
                        / 2,
                ),
                VideoPixelFormat::Rgba8888 => (
                    SCE_AVCDEC_PIXELFORMAT_RGBA8888 as u32,
                    direct_target.pitch / 4,
                    (direct_target.pitch / 4).saturating_mul(self.height) * 4,
                ),
            };
            if output_pitch < self.width {
                bail!(
                    "direct video texture pitch {output_pitch} is smaller than {}",
                    self.width
                );
            }
            if required_capacity > output_capacity {
                bail!(
                    "video output needs {required_capacity} bytes but texture has {output_capacity}"
                );
            }
            Ok((pixel_type, output_pitch, output_ptr))
        }

        fn build_picture(
            &self,
            pixel_type: u32,
            output_pitch: u32,
            output_ptr: *mut u8,
            format: VideoPixelFormat,
        ) -> SceAvcdecPicture {
            SceAvcdecPicture {
                size: size_of::<SceAvcdecPicture>() as u32,
                frame: SceAvcdecFrame {
                    pixelType: pixel_type,
                    framePitch: output_pitch,
                    frameWidth: self.width,
                    frameHeight: self.height,
                    horizontalSize: self.width,
                    verticalSize: self.height,
                    frameCropLeftOffset: 0,
                    frameCropRightOffset: 0,
                    frameCropTopOffset: 0,
                    frameCropBottomOffset: 0,
                    opt: SceAvcdecFrameOption {
                        rgba: SceAvcdecFrameOptionRGBA {
                            alpha: 0xff,
                            cscCoefficient: 1, // ITU-R BT.709 for GFN HD video
                            reserved: [0; 14],
                        },
                    },
                    pPicture: match format {
                        VideoPixelFormat::Bgr565 | VideoPixelFormat::Rgba8888 => {
                            [output_ptr.cast(), std::ptr::null_mut()]
                        }
                        VideoPixelFormat::Iyuv | VideoPixelFormat::Nv12 => {
                            [output_ptr.cast(), unsafe {
                                output_ptr.add((output_pitch * self.height) as usize).cast()
                            }]
                        }
                    },
                },
                info: unsafe { std::mem::zeroed() },
            }
        }

        fn get_picture_internal(
            &mut self,
            direct_target: VideoTextureTarget,
            format: VideoPixelFormat,
        ) -> Result<Option<u64>> {
            unsafe {
                let (pixel_type, output_pitch, output_ptr) =
                    self.picture_layout(direct_target, format)?;
                let mut picture = self.build_picture(pixel_type, output_pitch, output_ptr, format);
                let mut picture_ptr: *mut SceAvcdecPicture = &mut picture;
                let mut array_picture = SceAvcdecArrayPicture {
                    numOfOutput: 0,
                    numOfElm: 1,
                    pPicture: &mut picture_ptr,
                };
                picture.info.pts.upper = u32::MAX;
                picture.info.pts.lower = u32::MAX;
                let mut work: SceAvcdecPicture = std::mem::zeroed();
                let mut work_ptr = &mut work as *mut SceAvcdecPicture;
                let mut work_picture = SceAvcdecArrayPicture {
                    numOfOutput: 0,
                    numOfElm: 0,
                    pPicture: &mut work_ptr,
                };

                let ret = sceAvcdecDecodeGetPictureWithWorkPictureInternal(
                    &mut self.decoder.ctrl,
                    &mut array_picture,
                    &mut work_picture,
                    &mut self.decoder_timeout,
                );
                if ret < 0 {
                    bail!("sceAvcdecDecodeGetPictureWithWorkPictureInternal failed: {ret:#x}");
                }
                if work_picture.numOfOutput != 0 {
                    bail!("unexpected internal work-picture output");
                }
                if array_picture.numOfOutput == 0 {
                    return Ok(None);
                }
                if array_picture.numOfOutput != 1
                    || picture_ptr != &mut picture as *mut SceAvcdecPicture
                {
                    bail!("invalid internal picture count or pointer");
                }
                if picture.frame.framePitch != output_pitch || picture.frame.pixelType != pixel_type
                {
                    bail!("unexpected internal picture layout");
                }
                let returned_pts =
                    ((picture.info.pts.upper as u64) << 32) | picture.info.pts.lower as u64;
                if returned_pts == 0 || returned_pts == u64::MAX {
                    bail!("invalid internal picture PTS");
                }
                Ok(Some(returned_pts))
            }
        }

        fn get_picture_public(
            &mut self,
            direct_target: VideoTextureTarget,
            format: VideoPixelFormat,
        ) -> Result<Option<u64>> {
            let Some((access_unit, access_unit_len)) = self.pending_public_au.take() else {
                return Ok(None);
            };
            let input_pts = self.next_au_seq.saturating_mul(AU_PTS_STEP);

            unsafe {
                let (pixel_type, output_pitch, output_ptr) =
                    self.picture_layout(direct_target, format)?;
                let mut picture = self.build_picture(pixel_type, output_pitch, output_ptr, format);
                let mut picture_ptr: *mut SceAvcdecPicture = &mut picture;
                let mut array_picture = SceAvcdecArrayPicture {
                    numOfOutput: 0,
                    numOfElm: 1,
                    pPicture: &mut picture_ptr,
                };

                let au = SceAvcdecAu {
                    pts: SceVideodecTimeStamp {
                        upper: (input_pts >> 32) as u32,
                        lower: input_pts as u32,
                    },
                    dts: SceVideodecTimeStamp {
                        upper: (input_pts >> 32) as u32,
                        lower: input_pts as u32,
                    },
                    es: SceAvcdecBuf {
                        pBuf: access_unit.as_ptr() as *mut c_void,
                        size: access_unit_len as u32,
                    },
                };

                let ret = sceAvcdecDecode(&self.decoder.ctrl, &au, &mut array_picture);
                if ret < 0 {
                    bail!("sceAvcdecDecode failed: {ret:#x}");
                }
                if array_picture.numOfOutput > 0 {
                    self.ever_output = true;
                    return Ok(Some(input_pts));
                }
                if !ENABLE_EMPTY_AU_PULL || !self.ever_output {
                    return Ok(None);
                }

                // Empty-AU pull (green-vita B410): the decoder held this picture back, so ask
                // for it now instead of waiting for the next AU, one frame (~16 ms) later.
                let mut picture = self.build_picture(pixel_type, output_pitch, output_ptr, format);
                picture.info.pts = SceVideodecTimeStamp {
                    upper: u32::MAX,
                    lower: u32::MAX,
                };
                let mut picture_ptr: *mut SceAvcdecPicture = &mut picture;
                let mut array_picture = SceAvcdecArrayPicture {
                    numOfOutput: 0,
                    numOfElm: 1,
                    pPicture: &mut picture_ptr,
                };
                let empty = SceAvcdecAu {
                    es: SceAvcdecBuf {
                        pBuf: std::ptr::null_mut(),
                        size: 0,
                    },
                    ..au
                };
                let ret = sceAvcdecDecode(&self.decoder.ctrl, &empty, &mut array_picture);
                let returned_pts =
                    ((picture.info.pts.upper as u64) << 32) | picture.info.pts.lower as u64;
                if ret < 0
                    || array_picture.numOfOutput != 1
                    || returned_pts == u64::MAX
                    || returned_pts > input_pts
                {
                    // A failed pull is harmless: the picture still comes out with the next AU.
                    return Ok(None);
                }
                Ok(Some(returned_pts))
            }
        }
    }

    unsafe impl Send for HwVideoDecoder {}
}

#[cfg(target_os = "vita")]
pub use vita::HwVideoDecoder;

#[cfg(not(target_os = "vita"))]
pub struct HwVideoDecoder;

#[cfg(not(target_os = "vita"))]
impl HwVideoDecoder {
    pub fn new(_config: DecoderConfig) -> Result<Self> {
        anyhow::bail!("hardware H.264 decoder is only available on the PS Vita target")
    }

    pub fn submitted_sequence(&self) -> u64 {
        0
    }

    pub fn submit_access_unit(&mut self, _access_unit: &[u8]) -> Result<()> {
        anyhow::bail!("hardware H.264 decoder is only available on the PS Vita target")
    }

    pub fn get_picture(
        &mut self,
        _direct_target: VideoTextureTarget,
        _format: VideoPixelFormat,
    ) -> Result<Option<u64>> {
        anyhow::bail!("hardware H.264 decoder is only available on the PS Vita target")
    }
}
