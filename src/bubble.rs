//! LiveArea bubbles: a per-game shortcut on the home screen that relaunches OpenNOW straight
//! into that game.
//!
//! A bubble is a tiny app (`bubble/main.c`, built by build.rs into `app0:bubble/eboot.bin`) that
//! reads `app0:appid.txt` and calls `psgm:play?titleid=OPENNOWV0&param=<appId>`. This module
//! builds the package (param.sfo, head.bin, 8-bit LiveArea art) and installs it with the system
//! promoter, and reads the `param=` OpenNOW was launched with.

use anyhow::{Context, Result, bail};
use reqwest::Client;
use std::path::{Path, PathBuf};

const STAGING_DIR: &str = "ux0:data/opennow-vita/bubble_tmp";
const FORWARDER_EBOOT: &str = "app0:bubble/eboot.bin";
const HEAD_TEMPLATE: &[u8] = include_bytes!("../bubble/head.bin");

/// GFN app ids are numeric today; allow a little more but nothing that could break the URI or
/// a path.
pub fn valid_app_id(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Stable per-game title id, so re-creating a bubble updates it instead of adding another.
/// shortcut: two games can hash to the same id (1 in 100k), the second then replaces the first.
pub fn title_id_for(app_id: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in app_id.bytes() {
        hash = (hash ^ byte as u32).wrapping_mul(0x0100_0193);
    }
    format!("OPNB{:05}", hash % 100_000)
}

/// Pulls `param=<appId>` out of the string `sceAppMgrGetAppParam` returns.
pub fn parse_launch_param(raw: &str) -> Option<String> {
    let value = raw
        .split(['&', '?'])
        .find_map(|pair| pair.strip_prefix("param="))?;
    valid_app_id(value).then(|| value.to_owned())
}

/// The app id OpenNOW was (re)launched with by a bubble, if any.
#[cfg(target_os = "vita")]
pub fn launch_param() -> Option<String> {
    let mut buf = [0u8; 1024];
    let ret = unsafe { vitasdk_sys::sceAppMgrGetAppParam(buf.as_mut_ptr().cast()) };
    if ret < 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    parse_launch_param(std::str::from_utf8(&buf[..end]).ok()?)
}

#[cfg(not(target_os = "vita"))]
pub fn launch_param() -> Option<String> {
    None
}

// ---- param.sfo -------------------------------------------------------------------------------

enum SfoValue {
    Text(String, u32),
    Int(u32),
}

/// Same keys, order, defaults and sizes `vita-mksfoex -s TITLE_ID=.. "<title>"` writes
/// (checked byte-for-byte against bubble/test_ref.sfo).
pub fn build_sfo(title_id: &str, title: &str) -> Vec<u8> {
    let text = |s: &str, max: u32| SfoValue::Text(s.to_owned(), max);
    let stitle = truncate_utf8(title, 51);
    let title = truncate_utf8(title, 127);
    let entries: [(&str, SfoValue); 19] = [
        ("APP_VER", text("00.00", 8)),
        ("ATTRIBUTE", SfoValue::Int(0x8000)),
        ("ATTRIBUTE2", SfoValue::Int(0)),
        ("ATTRIBUTE_MINOR", SfoValue::Int(0x10)),
        ("BOOT_FILE", text("", 32)),
        ("CATEGORY", text("gd", 4)),
        ("CONTENT_ID", text("", 48)),
        ("EBOOT_APP_MEMSIZE", SfoValue::Int(0)),
        ("EBOOT_ATTRIBUTE", SfoValue::Int(0)),
        ("EBOOT_PHY_MEMSIZE", SfoValue::Int(0)),
        ("LAREA_TYPE", SfoValue::Int(0)),
        ("NP_COMMUNICATION_ID", text("", 16)),
        ("PARENTAL_LEVEL", SfoValue::Int(0)),
        ("PSP2_DISP_VER", text("00.000", 8)),
        ("PSP2_SYSTEM_VER", SfoValue::Int(0)),
        ("STITLE", text(stitle, 52)),
        ("TITLE", text(title, 128)),
        ("TITLE_ID", text(title_id, 12)),
        ("VERSION", text("00.00", 8)),
    ];

    let mut keys = Vec::new();
    let mut data = Vec::new();
    let mut index = Vec::new();
    for (key, value) in &entries {
        let key_offset = keys.len() as u16;
        keys.extend_from_slice(key.as_bytes());
        keys.push(0);
        let data_offset = data.len() as u32;
        let (fmt, len, max) = match value {
            SfoValue::Int(v) => {
                data.extend_from_slice(&v.to_le_bytes());
                (0x0404u16, 4u32, 4u32)
            }
            SfoValue::Text(s, max) => {
                let mut field = vec![0u8; *max as usize];
                field[..s.len()].copy_from_slice(s.as_bytes());
                data.extend_from_slice(&field);
                (0x0204, s.len() as u32 + 1, *max)
            }
        };
        index.extend_from_slice(&key_offset.to_le_bytes());
        index.extend_from_slice(&fmt.to_le_bytes());
        index.extend_from_slice(&len.to_le_bytes());
        index.extend_from_slice(&max.to_le_bytes());
        index.extend_from_slice(&data_offset.to_le_bytes());
    }
    while keys.len() % 4 != 0 {
        keys.push(0);
    }
    let key_start = 20 + index.len() as u32;
    let data_start = key_start + keys.len() as u32;
    let mut out = Vec::with_capacity(data_start as usize + data.len());
    out.extend_from_slice(b"\0PSF");
    out.extend_from_slice(&0x0101u32.to_le_bytes());
    out.extend_from_slice(&key_start.to_le_bytes());
    out.extend_from_slice(&data_start.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    out.extend_from_slice(&index);
    out.extend_from_slice(&keys);
    out.extend_from_slice(&data);
    out
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    let mut end = s.len().min(max_bytes);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ---- head.bin (ported from vitaForge src/install/head.rs) ------------------------------------

fn sha1(data: &[u8]) -> [u8; 20] {
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, data);
    let mut out = [0u8; 20];
    out.copy_from_slice(digest.as_ref());
    out
}

fn fpkg_hmac(data: &[u8]) -> [u8; 16] {
    let first = sha1(data);
    let mut block = [0u8; 64];
    block[0..8].copy_from_slice(&first[4..12]);
    block[8..16].copy_from_slice(&first[4..12]);
    block[16..20].copy_from_slice(&first[12..16]);
    block[20] = first[16];
    block[21] = first[1];
    block[22] = first[2];
    block[23] = first[3];
    let mirrored: [u8; 8] = block[16..24].try_into().expect("8 bytes");
    block[24..32].copy_from_slice(&mirrored);
    let second = sha1(&block);
    let mut hmac = [0u8; 16];
    hmac.copy_from_slice(&second[..16]);
    hmac
}

fn be_u32(bytes: &[u8], offset: usize) -> Result<usize> {
    let s = bytes
        .get(offset..offset + 4)
        .context("head template truncated")?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as usize)
}

fn write_at(buf: &mut [u8], offset: usize, bytes: &[u8]) -> Result<()> {
    buf.get_mut(offset..offset + bytes.len())
        .context("head.bin write out of range")?
        .copy_from_slice(bytes);
    Ok(())
}

fn build_head(title_id: &str) -> Result<Vec<u8>> {
    let mut head = HEAD_TEMPLATE.to_vec();
    let content_id = format!("EP9000-{title_id}_00-0000000000000000");
    let mut id_field = [0u8; 48];
    id_field[..content_id.len().min(48)]
        .copy_from_slice(&content_id.as_bytes()[..content_id.len().min(48)]);
    write_at(&mut head, 0x30, &id_field)?;
    let header_len = be_u32(&head, 0xD0)?;
    let hmac = fpkg_hmac(head.get(..header_len).context("head header range")?);
    write_at(&mut head, header_len, &hmac)?;
    let info_offset = be_u32(&head, 0x08)?;
    let info_len = be_u32(&head, 0x10)?;
    let info_out = be_u32(&head, 0xD4)?;
    let info_end = info_offset + info_len.saturating_sub(64);
    let hmac = fpkg_hmac(head.get(info_offset..info_end).context("head info range")?);
    write_at(&mut head, info_out, &hmac)?;
    let total_len = be_u32(&head, 0xE8)?;
    let hmac = fpkg_hmac(head.get(..total_len).context("head total range")?);
    write_at(&mut head, total_len, &hmac)?;
    Ok(head)
}

// ---- LiveArea art ------------------------------------------------------------------------------

/// Center-crops to the target aspect, scales, and encodes as the 8-bit palette PNG LiveArea
/// requires (a truecolor PNG makes the promoter reject the package).
fn livearea_png(image: &image::RgbaImage, width: u32, height: u32) -> Result<Vec<u8>> {
    let (iw, ih) = image.dimensions();
    let target = width as f32 / height as f32;
    let (cw, ch) = if iw as f32 / ih as f32 > target {
        (((ih as f32) * target).round() as u32, ih)
    } else {
        (iw, ((iw as f32) / target).round() as u32)
    };
    let (cw, ch) = (cw.clamp(1, iw), ch.clamp(1, ih));
    let cropped = image::imageops::crop_imm(image, (iw - cw) / 2, (ih - ch) / 2, cw, ch).to_image();
    let scaled = image::imageops::resize(
        &cropped,
        width,
        height,
        image::imageops::FilterType::Triangle,
    );

    let rgba = scaled.as_raw();
    let quant = color_quant::NeuQuant::new(10, 256, rgba);
    let palette = quant.color_map_rgb();
    let indices: Vec<u8> = rgba
        .chunks_exact(4)
        .map(|px| quant.index_of(px) as u8)
        .collect();

    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Indexed);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_palette(palette);
    let mut writer = encoder.write_header().context("png header")?;
    writer.write_image_data(&indices).context("png data")?;
    writer.finish().context("png finish")?;
    Ok(out)
}

fn sized(url: &str, width: u32) -> String {
    let base = url.split(';').next().unwrap_or(url);
    if base.contains("img.nvidiagrid.net") {
        format!("{base};f=jpeg;w={width}")
    } else {
        url.to_owned()
    }
}

async fn fetch_image(client: &Client, url: &str) -> Result<image::RgbaImage> {
    let bytes = client
        .get(url)
        .send()
        .await
        .context("art request failed")?
        .error_for_status()
        .context("art request rejected")?
        .bytes()
        .await
        .context("art body")?;
    tokio::task::spawn_blocking(move || {
        image::load_from_memory(&bytes)
            .map(|image| image.to_rgba8())
            .context("art decode failed")
    })
    .await
    .context("art decode task panicked")?
}

fn livearea_template(title: &str) -> String {
    let escaped = title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        r##"<?xml version="1.0" encoding="utf-8"?>
<livearea style="a1" format-ver="01.00" content-rev="1">
    <livearea-background>
        <image>bg0.png</image>
    </livearea-background>
    <gate>
        <startup-image>startup.png</startup-image>
    </gate>
    <frame id="frame3" multi="o" autoflip="0" rev="1">
        <liveitem default="on">
            <text align="center" valign="bottom" text-align="center" text-valign="bottom" margin-bottom="12">
                <str color="#ffffff" size="28" bold="on" shadow="on">{escaped}</str>
            </text>
        </liveitem>
    </frame>
</livearea>
"##
    )
}

// ---- create ------------------------------------------------------------------------------------

/// What the UI needs to build a bubble for one game.
#[derive(Clone, Debug)]
pub struct BubbleRequest {
    pub app_id: String,
    pub title: String,
    pub cover_url: Option<String>,
    pub art_url: Option<String>,
}

/// Builds and installs (or updates) the bubble for `request`; returns its title id.
/// Steps [`create`] reports through its progress counter, for the UI.
pub const STEP_DOWNLOAD: u8 = 1;
pub const STEP_IMAGES: u8 = 2;
pub const STEP_INSTALL: u8 = 3;

pub async fn create(
    client: &Client,
    request: BubbleRequest,
    progress: std::sync::Arc<std::sync::atomic::AtomicU8>,
) -> Result<String> {
    use std::sync::atomic::Ordering;
    progress.store(STEP_DOWNLOAD, Ordering::Relaxed);
    if !valid_app_id(&request.app_id) {
        bail!("invalid app id {:?}", request.app_id);
    }
    let title_id = title_id_for(&request.app_id);
    let cover_url = request
        .cover_url
        .as_deref()
        .or(request.art_url.as_deref())
        .context("this game has no artwork for a bubble")?;
    let art_url = request.art_url.as_deref().unwrap_or(cover_url);

    let cover = fetch_image(client, &sized(cover_url, 256)).await?;
    let art = fetch_image(client, &sized(art_url, 960)).await?;

    let title = request.title.clone();
    let app_id = request.app_id.clone();
    let id = title_id.clone();
    progress.store(STEP_IMAGES, Ordering::Relaxed);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let dir = PathBuf::from(STAGING_DIR);
        let _ = std::fs::remove_dir_all(&dir);
        let result = stage(&dir, &id, &title, &app_id, &cover, &art).and_then(|()| {
            progress.store(STEP_INSTALL, Ordering::Relaxed);
            promote(STAGING_DIR)
        });
        let _ = std::fs::remove_dir_all(&dir);
        result
    })
    .await
    .context("bubble task panicked")??;
    Ok(title_id)
}

fn stage(
    dir: &Path,
    title_id: &str,
    title: &str,
    app_id: &str,
    cover: &image::RgbaImage,
    art: &image::RgbaImage,
) -> Result<()> {
    let livearea = dir.join("sce_sys/livearea/contents");
    std::fs::create_dir_all(&livearea).context("couldn't create the bubble folder")?;
    std::fs::create_dir_all(dir.join("sce_sys/package"))?;
    std::fs::copy(FORWARDER_EBOOT, dir.join("eboot.bin"))
        .context("bubble forwarder missing from the VPK")?;
    std::fs::write(dir.join("appid.txt"), app_id)?;
    std::fs::write(dir.join("sce_sys/param.sfo"), build_sfo(title_id, title))?;
    std::fs::write(dir.join("sce_sys/package/head.bin"), build_head(title_id)?)?;
    std::fs::write(
        dir.join("sce_sys/icon0.png"),
        livearea_png(cover, 128, 128)?,
    )?;
    std::fs::write(livearea.join("bg0.png"), livearea_png(art, 840, 500)?)?;
    std::fs::write(livearea.join("startup.png"), livearea_png(art, 280, 158)?)?;
    std::fs::write(livearea.join("template.xml"), livearea_template(title))?;
    Ok(())
}

// ---- promoter (ported from vitaForge src/install/promoter.rs) ---------------------------------

/// Opens a promoter session (PAF + promoter sysmodules), runs `f`, and always closes it.
#[cfg(target_os = "vita")]
fn with_promoter<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    use vitasdk_sys::*;

    // One session at a time: the promoter is a system-wide singleton.
    static PROMOTER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = PROMOTER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

    struct Session;
    impl Drop for Session {
        fn drop(&mut self) {
            unsafe {
                scePromoterUtilityExit();
                sceSysmoduleUnloadModuleInternal(SCE_SYSMODULE_INTERNAL_PROMOTER_UTIL);
                let mut opt = SceSysmoduleOpt {
                    flags: 0,
                    result: std::ptr::null_mut(),
                    unused: [0; 2],
                };
                sceSysmoduleUnloadModuleInternalWithArg(
                    SCE_SYSMODULE_INTERNAL_PAF,
                    0,
                    std::ptr::null_mut(),
                    &mut opt,
                );
            }
        }
    }

    unsafe {
        let mut opt_storage = [0u32; 0x100];
        opt_storage[1] = opt_storage.as_ptr() as u32;
        let mut paf_args: [u32; 5] = [0x400000, 0xEA60, 0x40000, 0, 0];
        let ret = sceSysmoduleLoadModuleInternalWithArg(
            SCE_SYSMODULE_INTERNAL_PAF,
            std::mem::size_of_val(&paf_args) as u32,
            paf_args.as_mut_ptr().cast(),
            opt_storage.as_mut_ptr().cast(),
        );
        if ret < 0 {
            bail!("couldn't load the paf sysmodule ({ret:#010x})");
        }
        let ret = sceSysmoduleLoadModuleInternal(SCE_SYSMODULE_INTERNAL_PROMOTER_UTIL);
        if ret < 0 {
            bail!("couldn't load the promoter sysmodule ({ret:#010x})");
        }
        let ret = scePromoterUtilityInit();
        if ret < 0 {
            bail!("scePromoterUtilityInit failed ({ret:#010x})");
        }
    }
    let _session = Session;
    f()
}

#[cfg(target_os = "vita")]
fn promote(dir: &str) -> Result<()> {
    use vitasdk_sys::*;
    let path = std::ffi::CString::new(dir)?;
    with_promoter(|| unsafe {
        let ret = scePromoterUtilityPromotePkg(path.as_ptr(), 0);
        if ret < 0 {
            bail!("scePromoterUtilityPromotePkg failed ({ret:#010x})");
        }
        loop {
            let mut state: i32 = 0;
            let ret = scePromoterUtilityGetState(&mut state);
            if ret < 0 {
                bail!("scePromoterUtilityGetState failed ({ret:#010x})");
            }
            if state == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let mut result: i32 = 0;
        if scePromoterUtilityGetResult(&mut result) >= 0 && result < 0 {
            bail!("the system rejected the bubble ({result:#010x})");
        }
        Ok(())
    })
}

#[cfg(target_os = "vita")]
fn title_installed(title_id: &str) -> Result<bool> {
    let id = std::ffi::CString::new(title_id)?;
    with_promoter(|| {
        let mut res: i32 = 0;
        let ret = unsafe { vitasdk_sys::scePromoterUtilityCheckExist(id.as_ptr(), &mut res) };
        Ok(ret >= 0 && res == 1)
    })
}

#[cfg(not(target_os = "vita"))]
fn promote(_dir: &str) -> Result<()> {
    bail!("bubbles can only be installed on a PS Vita")
}

#[cfg(not(target_os = "vita"))]
fn title_installed(_title_id: &str) -> Result<bool> {
    Ok(false)
}

/// Whether this game's bubble is already on the home screen.
pub async fn installed(app_id: String) -> Result<bool> {
    let title_id = title_id_for(&app_id);
    tokio::task::spawn_blocking(move || title_installed(&title_id))
        .await
        .context("bubble check task panicked")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sfo_matches_vita_mksfoex() {
        assert_eq!(
            build_sfo("OPNB12345", "Test Game"),
            include_bytes!("../bubble/test_ref.sfo")
        );
    }

    #[test]
    fn launch_param_is_validated() {
        assert_eq!(
            parse_launch_param("type=LAUNCH_APP_BY_URI&param=100932911"),
            Some("100932911".into())
        );
        assert_eq!(parse_launch_param("param=12&x=1"), Some("12".into()));
        assert_eq!(parse_launch_param("param=../evil"), None);
        assert_eq!(parse_launch_param("param="), None);
        assert_eq!(parse_launch_param(""), None);
    }

    #[test]
    fn title_id_is_stable_and_well_formed() {
        let id = title_id_for("100932911");
        assert_eq!(id, title_id_for("100932911"));
        assert_eq!(id.len(), 9);
        assert!(id.starts_with("OPNB") && id[4..].bytes().all(|b| b.is_ascii_digit()));
    }
}
