//! NVIDIA 그래픽카드: NVENC를 직접 부른다 (Media Foundation 인코더보다 빠름).
//!
//! 지금 파이썬 호스트(FFmpeg h264_nvenc)와 같은 설정: 프리셋 P2 + 초저지연 튜닝, CBR, 약 125ms VBV, B 프레임 없음,
//! 키 프레임은 요청할 때만(그때 SPS/PPS도 같이). 동기 모드라서 encode()가 끝나면 그 프레임의 패킷이 나온다.
//! 입력은 우리가 만든 NV12 텍스처(BT.709 제한 범위)를 미리 등록해 두고 매번 map/unmap만 한다 → 복사 없음.
//! 구조체 배치는 mini-nvcodec(SDK 13.1 헤더와 대조된 것)을 쓰고, API 버전은 드라이버에 맞춰 고른다.

use std::ffi::c_void;
use std::mem::zeroed;

use mini_nvcodec::guids::*;
use mini_nvcodec::nvenc_sys::*;
use mini_nvcodec::nvenc_ver::{API_VERSION_LADDER, NvencApiVersion};
use mini_nvcodec::{NvencApi, try_init_nvenc};
use windows::Win32::Graphics::Direct3D11::*;
use windows::core::Interface;

use crate::encode::Codec;

pub struct NvEncoder {
    api: &'static NvencApi,
    enc: *mut c_void,
    rung: NvencApiVersion,
    bitstream: NV_ENC_OUTPUT_PTR,
    /// 등록한 입력 텍스처 (텍스처 포인터, 등록 핸들)
    inputs: Vec<(usize, NV_ENC_REGISTERED_PTR, ID3D11Texture2D)>,
    w: u32,
    h: u32,
    frame: u32,
    pub name: String,
    /// 처음 설정 (비트레이트를 바꿀 때 이것을 고쳐서 다시 넘긴다 — init.encodeConfig는 cfg를 가리킴)
    cfg: Box<NV_ENC_CONFIG>,
    init: NV_ENC_INITIALIZE_PARAMS,
}

// NVENC 세션은 한 스레드에서만 쓰지만, 만든 스레드에서 인코더 스레드로 옮길 수는 있다.
unsafe impl Send for NvEncoder {}

fn ok(st: NVENCSTATUS, what: &str) -> Result<(), String> {
    if st == NVENCSTATUS::SUCCESS { Ok(()) } else { Err(format!("{what}: NVENC 오류 {}", st.0)) }
}

fn codec_guid(c: Codec) -> GUID {
    match c {
        Codec::H264 => NV_ENC_CODEC_H264_GUID,
        Codec::Hevc => NV_ENC_CODEC_HEVC_GUID,
        Codec::Av1 => NV_ENC_CODEC_AV1_GUID,
    }
}

fn set_vui(v: &mut NV_ENC_CONFIG_H264_VUI_PARAMETERS) {
    // BT.709 제한 범위 (변환기 convert.rs와 같은 값) — 뷰어가 이 표시를 보고 색을 맞춘다
    v.videoSignalTypePresentFlag = 1;
    v.videoFormat = NV_ENC_VUI_VIDEO_FORMAT(5); // 지정 안 함
    v.videoFullRangeFlag = 0;
    v.colourDescriptionPresentFlag = 1;
    v.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES(1);
    v.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC(1);
    v.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS(1);
    // "프레임 순서를 바꾸지 않음(max_num_reorder_frames = 0)"을 스트림에 적는다. 없으면 브라우저(WebCodecs)의
    // H.264 디코더가 프레임 몇 장을 쥐고 있다가 내놓아서 지연이 늘고, 코덱 비교에서 H.264가 '실패'로 나왔다
    v.bitstreamRestrictionFlag = 1;
}

impl NvEncoder {
    /// textures: 인코더에 넣을 NV12 텍스처들 (변환기의 링, 미리 등록)
    pub fn new(device: &ID3D11Device, codec: Codec, w: u32, h: u32, fps: u32, bitrate: u32,
               textures: &[ID3D11Texture2D]) -> Result<NvEncoder, String> {
        let api = try_init_nvenc().ok_or("NVENC를 쓸 수 없음 (NVIDIA 그래픽카드·드라이버 없음)")?;
        if codec == Codec::Av1 {
            return Err("AV1은 아직 NVENC 직접 경로가 없음".into());
        }
        unsafe {
            // 세션 열기: 드라이버가 받아 주는 가장 새 API 버전
            let mut enc: *mut c_void = std::ptr::null_mut();
            let mut rung = None;
            for r in API_VERSION_LADDER {
                if r > api.created_with {
                    continue;
                }
                let mut open: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = zeroed();
                open.version = r.open_encode_session_ex_params_ver();
                open.deviceType = NV_ENC_DEVICE_TYPE::DIRECTX;
                open.device = device.as_raw();
                open.apiVersion = r.nvencapi_version();
                let st = (api.nvEncOpenEncodeSessionEx)(&mut open, &mut enc);
                if st == NVENCSTATUS::SUCCESS {
                    rung = Some(r);
                    break;
                }
                if !enc.is_null() {
                    (api.nvEncDestroyEncoder)(enc);
                    enc = std::ptr::null_mut();
                }
                if st != NVENCSTATUS::ERR_INVALID_VERSION {
                    return Err(format!("NVENC 세션을 열지 못함: 오류 {}", st.0));
                }
            }
            let rung = rung.ok_or("드라이버가 너무 오래됨 (NVENC API 12.0 이상 필요)")?;
            let mut me = NvEncoder {
                api,
                enc,
                rung,
                bitstream: std::ptr::null_mut(),
                inputs: Vec::new(),
                w,
                h,
                frame: 0,
                name: String::new(),
                cfg: Box::new(zeroed()),
                init: zeroed(),
            };
            let preset = match std::env::var("RH_NVENC_PRESET").ok().as_deref() {
                Some("p1") => NV_ENC_PRESET_P1_GUID,
                Some("p3") => NV_ENC_PRESET_P3_GUID,
                Some("p4") => NV_ENC_PRESET_P4_GUID,
                _ => NV_ENC_PRESET_P2_GUID,
            };
            let tuning = NV_ENC_TUNING_INFO::ULTRA_LOW_LATENCY;
            let mut pc: Box<NV_ENC_PRESET_CONFIG> = Box::new(zeroed());
            pc.version = rung.preset_config_ver();
            pc.presetCfg.version = rung.config_ver();
            ok((api.nvEncGetEncodePresetConfigEx)(enc, codec_guid(codec), preset, tuning, &mut *pc), "프리셋")?;
            let mut cfg: Box<NV_ENC_CONFIG> = Box::new(pc.presetCfg);
            cfg.version = rung.config_ver();
            cfg.gopLength = NVENC_INFINITE_GOPLENGTH;
            cfg.frameIntervalP = 1; // B 프레임 없음
            cfg.rcParams.version = rung.rc_params_ver();
            cfg.rcParams.rateControlMode = NV_ENC_PARAMS_RC_MODE::CBR;
            cfg.rcParams.averageBitRate = bitrate;
            cfg.rcParams.maxBitRate = bitrate;
            cfg.rcParams.vbvBufferSize = bitrate / 8; // 약 125ms (키 프레임 폭주 완화)
            cfg.rcParams.vbvInitialDelay = bitrate / 8;
            match codec {
                Codec::H264 => {
                    let c = &mut cfg.encodeCodecConfig.h264Config;
                    c.idrPeriod = NVENC_INFINITE_GOPLENGTH;
                    set_vui(&mut c.h264VUIParameters);
                }
                Codec::Hevc => {
                    let c = &mut cfg.encodeCodecConfig.hevcConfig;
                    c.idrPeriod = NVENC_INFINITE_GOPLENGTH;
                    set_vui(&mut c.hevcVUIParameters);
                }
                Codec::Av1 => {}
            }
            let mut init: NV_ENC_INITIALIZE_PARAMS = zeroed();
            init.version = rung.initialize_params_ver();
            init.encodeGUID = codec_guid(codec);
            init.presetGUID = preset;
            init.encodeWidth = w;
            init.encodeHeight = h;
            init.darWidth = w;
            init.darHeight = h;
            init.frameRateNum = fps.max(1);
            init.frameRateDen = 1;
            init.enableEncodeAsync = 0;
            init.enablePTD = 1;
            init.encodeConfig = &mut *cfg;
            init.maxEncodeWidth = w;
            init.maxEncodeHeight = h;
            init.tuningInfo = tuning;
            init.bufferFormat = NV_ENC_BUFFER_FORMAT::NV12;
            ok((api.nvEncInitializeEncoder)(enc, &mut init), "인코더 초기화")?;
            me.cfg = cfg;
            me.init = init;
            me.init.encodeConfig = &mut *me.cfg;

            let mut bs: NV_ENC_CREATE_BITSTREAM_BUFFER = zeroed();
            bs.version = rung.create_bitstream_buffer_ver();
            ok((api.nvEncCreateBitstreamBuffer)(enc, &mut bs), "출력 버퍼")?;
            me.bitstream = bs.bitstreamBuffer;

            for t in textures {
                let mut rr: NV_ENC_REGISTER_RESOURCE = zeroed();
                rr.version = rung.register_resource_ver();
                rr.resourceType = NV_ENC_INPUT_RESOURCE_TYPE::DIRECTX;
                rr.width = w;
                rr.height = h;
                rr.resourceToRegister = t.as_raw();
                rr.bufferFormat = NV_ENC_BUFFER_FORMAT::NV12;
                rr.bufferUsage = NV_ENC_BUFFER_USAGE::INPUT_IMAGE;
                ok((api.nvEncRegisterResource)(enc, &mut rr), "입력 등록")?;
                me.inputs.push((t.as_raw() as usize, rr.registeredResource, t.clone()));
            }
            let (maj, min) = rung.major_minor();
            let p = match std::env::var("RH_NVENC_PRESET").ok().as_deref() {
                Some(s @ ("p1" | "p3" | "p4")) => s.to_uppercase(),
                _ => "P2".into(),
            };
            me.name = format!("NVENC {:?} {p} ultra-low latency (API {maj}.{min})", codec);
            Ok(me)
        }
    }

    /// 비트레이트 바꾸기 (키 프레임 없이, 다음 프레임부터)
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<(), String> {
        unsafe {
            let rc = &mut self.cfg.rcParams;
            rc.averageBitRate = bitrate;
            rc.maxBitRate = bitrate;
            rc.vbvBufferSize = bitrate / 8;
            rc.vbvInitialDelay = bitrate / 8;
            let mut rp: NV_ENC_RECONFIGURE_PARAMS = zeroed();
            rp.version = self.rung.reconfigure_params_ver();
            rp.reInitEncodeParams = self.init;
            rp.reInitEncodeParams.encodeConfig = &mut *self.cfg;
            ok((self.api.nvEncReconfigureEncoder)(self.enc, &mut rp), "비트레이트 변경")
        }
    }

    /// 등록해 둔 NV12 텍스처 하나를 인코딩 → (패킷, 키 프레임인지)
    pub fn encode(&mut self, tex: &ID3D11Texture2D, key: bool) -> Result<(Vec<u8>, bool), String> {
        let reg = self
            .inputs
            .iter()
            .find(|(p, _, _)| *p == tex.as_raw() as usize)
            .map(|(_, r, _)| *r)
            .ok_or("등록 안 된 텍스처")?;
        let api = self.api;
        let r = self.rung;
        unsafe {
            let mut mp: NV_ENC_MAP_INPUT_RESOURCE = zeroed();
            mp.version = r.map_input_resource_ver();
            mp.registeredResource = reg;
            ok((api.nvEncMapInputResource)(self.enc, &mut mp), "입력 map")?;
            let res = (|| {
                let mut pic: NV_ENC_PIC_PARAMS = zeroed();
                pic.version = r.pic_params_ver();
                pic.inputWidth = self.w;
                pic.inputHeight = self.h;
                pic.encodePicFlags = if key { NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS } else { 0 };
                pic.frameIdx = self.frame;
                pic.inputTimeStamp = self.frame as u64;
                pic.inputBuffer = mp.mappedResource;
                pic.outputBitstream = self.bitstream;
                pic.bufferFmt = mp.mappedBufferFmt;
                pic.pictureStruct = NV_ENC_PIC_STRUCT::FRAME;
                self.frame = self.frame.wrapping_add(1);
                ok((api.nvEncEncodePicture)(self.enc, &mut pic), "인코딩")?;
                let mut lk: NV_ENC_LOCK_BITSTREAM = zeroed();
                lk.version = r.lock_bitstream_ver();
                lk.outputBitstream = self.bitstream;
                ok((api.nvEncLockBitstream)(self.enc, &mut lk), "출력 lock")?;
                let data = std::slice::from_raw_parts(lk.bitstreamBufferPtr as *const u8, lk.bitstreamSizeInBytes as usize)
                    .to_vec();
                let is_key = lk.pictureType == NV_ENC_PIC_TYPE::IDR;
                let _ = (api.nvEncUnlockBitstream)(self.enc, self.bitstream);
                Ok((data, is_key))
            })();
            let _ = (api.nvEncUnmapInputResource)(self.enc, mp.mappedResource);
            res
        }
    }
}

impl Drop for NvEncoder {
    fn drop(&mut self) {
        unsafe {
            for (_, reg, _) in self.inputs.drain(..) {
                let _ = (self.api.nvEncUnregisterResource)(self.enc, reg);
            }
            if !self.bitstream.is_null() {
                let _ = (self.api.nvEncDestroyBitstreamBuffer)(self.enc, self.bitstream);
            }
            let _ = (self.api.nvEncDestroyEncoder)(self.enc);
        }
    }
}
