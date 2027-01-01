use std::{
    fs::File,
    io::{BufReader, Read},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use apolline_scene::{Project, Renderer, render::Fit};
use eframe::{
    egui::{self, Color32, Pos2, Rect, TextureId, pos2},
    glow::{self, HasContext},
};
use image::AnimationDecoder;

const TARGET_WIDTH: u32 = 1920;
const TARGET_HEIGHT: u32 = 1080;

pub struct WallpaperEntry {
    pub folder: String,
    pub title: String,
    pub kind: String,
}

struct Surface {
    framebuffer: glow::Framebuffer,
    texture: TextureId,
    width: u32,
    height: u32,
}

struct PreviewFrame {
    image: egui::ColorImage,
    duration: f32,
}

struct PreviewState {
    frames: Vec<PreviewFrame>,
    current: usize,
    elapsed: f32,
    texture: egui::TextureHandle,
    width: u32,
    height: u32,
}

struct VideoShared {
    frame: Mutex<Option<Arc<Vec<u8>>>>,
    version: AtomicU64,
    stop: AtomicBool,
    playing: AtomicBool,
    speed_bits: AtomicU32,
}

struct VideoState {
    texture: egui::TextureHandle,
    width: u32,
    height: u32,
    shared: Arc<VideoShared>,
    process: Arc<Mutex<Child>>,
    thread: Option<JoinHandle<()>>,
    version: u64,
}

impl VideoState {
    fn refresh(&mut self) -> bool {
        let version = self.shared.version.load(Ordering::Acquire);
        if version == self.version {
            return false;
        }
        let frame = self.shared.frame.lock().ok().and_then(|slot| slot.clone());
        let Some(bytes) = frame else {
            return false;
        };
        if bytes.len() != (self.width as usize * self.height as usize * 4) {
            return false;
        }
        let image = egui::ColorImage::from_rgba_premultiplied(
            [self.width as usize, self.height as usize],
            &bytes,
        );
        self.texture.set(image, egui::TextureOptions::LINEAR);
        self.version = version;
        true
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Ok(mut child) = self.process.lock() {
            let _ = child.kill();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for VideoState {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct Wallpaper {
    folder: Option<String>,
    renderer: Option<Renderer>,
    surface: Option<Surface>,
    preview: Option<PreviewState>,
    video: Option<VideoState>,
    warning: Option<String>,
    error: Option<String>,
    time: f32,
    last_tick: Option<Instant>,
    pointer: [f32; 2],
}

impl Default for Wallpaper {
    fn default() -> Self {
        Self {
            folder: None,
            renderer: None,
            surface: None,
            preview: None,
            video: None,
            warning: None,
            error: None,
            time: 0.0,
            last_tick: None,
            pointer: [0.0, 0.0],
        }
    }
}

impl Wallpaper {
    pub fn visible(&self) -> bool {
        (self.renderer.is_some() && self.surface.is_some())
            || self.preview.is_some()
            || self.video.is_some()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// Load the selected wallpaper folder when the preference changes.
    pub fn sync(
        &mut self,
        ctx: &egui::Context,
        frame: &mut eframe::Frame,
        folder: &str,
        wallpapers_dir: &Path,
        assets: Option<&Path>,
    ) {
        let folder = folder.trim();
        if self.folder.as_deref() == Some(folder) {
            return;
        }
        self.unload(frame);
        self.folder = Some(folder.to_owned());
        if folder.is_empty() {
            return;
        }
        let path = wallpapers_dir.join(folder);
        let kind = project_kind(&path).unwrap_or_default();
        if kind == "video" {
            match load_video(ctx, &path) {
                Ok(video) => {
                    self.video = Some(video);
                    return;
                }
                Err(error) => {
                    if let Ok(preview) = load_preview(ctx, &path) {
                        self.preview = Some(preview);
                        self.warning = Some(format!(
                            "视频壁纸加载失败：{error}；已改用预览动画显示。"
                        ));
                    } else {
                        self.error = Some(error);
                    }
                    return;
                }
            }
        }
        let scene_folder = kind == "scene";
        let Some(gl) = frame.gl().cloned() else {
            if scene_folder {
                if let Ok(preview) = load_preview(ctx, &path) {
                    self.preview = Some(preview);
                    self.warning = Some("无法使用 OpenGL，已改用壁纸预览动画显示。".into());
                    return;
                }
            }
            self.error = Some("OpenGL 上下文不可用".into());
            return;
        };
        let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            load_project(&path, assets, &gl)
        }));
        let loaded = match loaded {
            Ok(result) => result,
            Err(payload) => {
                let message = panic_message(payload.as_ref());
                crate::windows_app::log_line(
                    "panic.log",
                    &format!("[wallpaper] load_project panic: {message}"),
                );
                Err(format!("场景加载器内部错误：{message}"))
            }
        };
        match loaded {
            Ok((renderer, script)) => {
                let mut renderer = renderer;
                if let Some(stage) = script {
                    renderer.script(stage);
                }
                if let Err(error) = self.ensure_surface(frame) {
                    self.error = Some(error);
                    return;
                }
                self.renderer = Some(renderer);
                self.time = 0.0;
                self.last_tick = None;
                self.pointer = [0.0, 0.0];
            }
            Err(error) => {
                // The scene engine refuses scenes that use effects it does not
                // implement yet. Wallpaper Engine projects ship a preview
                // animation/image, so show that instead of leaving a blank UI.
                if scene_folder && let Ok(preview) = load_preview(ctx, &path) {
                    self.preview = Some(preview);
                    self.warning = Some(
                        "此场景包含当前渲染器暂不支持的效果，已改用壁纸预览动画作为背景。".into(),
                    );
                    return;
                }
                self.error = Some(error);
            }
        }
    }

    fn ensure_surface(&mut self, frame: &mut eframe::Frame) -> Result<(), String> {
        if self.surface.is_some() {
            return Ok(());
        }
        let Some(gl) = frame.gl().cloned() else {
            return Err("OpenGL 上下文不可用".into());
        };
        let width = TARGET_WIDTH;
        let height = TARGET_HEIGHT;
        unsafe {
            let texture = gl.create_texture().map_err(|e| format!("创建壁纸纹理失败：{e}"))?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                // egui samples textures as linear and re-encodes to sRGB; using an sRGB
                // texture here keeps the wallpaper's original gamma instead of washing it out.
                0x8C43, // GL_SRGB8_ALPHA8
                width as i32,
                height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.bind_texture(glow::TEXTURE_2D, None);
            let framebuffer = gl
                .create_framebuffer()
                .map_err(|e| format!("创建壁纸帧缓冲失败：{e}"))?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            if status != glow::FRAMEBUFFER_COMPLETE {
                gl.delete_framebuffer(framebuffer);
                gl.delete_texture(texture);
                return Err(format!("壁纸帧缓冲不完整：0x{status:x}"));
            }
            let texture_id = frame.register_native_glow_texture(texture);
            self.surface = Some(Surface {
                framebuffer,
                texture: texture_id,
                width,
                height,
            });
        }
        Ok(())
    }

    pub fn unload(&mut self, frame: &mut eframe::Frame) {
        if let Some(renderer) = self.renderer.take()
            && let Some(gl) = frame.gl()
        {
            unsafe { renderer.delete(gl) };
        }
        if let Some(mut video) = self.video.take() {
            video.stop();
        }
        self.error = None;
        self.warning = None;
        self.preview = None;
        self.time = 0.0;
        self.last_tick = None;
        self.pointer = [0.0, 0.0];
    }

    /// Advance and redraw the scene into its offscreen texture.
    pub fn render(
        &mut self,
        ctx: &egui::Context,
        frame: &mut eframe::Frame,
        motion: bool,
        speed: f32,
        spectrum: &[f32; fnmusic::spectrum::BANDS],
        pointer: Option<Pos2>,
        screen: Rect,
    ) {
        let now = Instant::now();
        let real_dt = self
            .last_tick
            .map(|then| (now - then).as_secs_f32().clamp(0.0, 0.1))
            .unwrap_or(0.0);
        self.last_tick = Some(now);
        let speed = speed.clamp(0.05, 4.0);
        if self.renderer.is_some() && self.surface.is_some() {
            self.render_scene(ctx, frame, motion, speed, real_dt, spectrum, pointer, screen);
            return;
        }
        if let Some(video) = self.video.as_mut() {
            video.shared.speed_bits.store(speed.to_bits(), Ordering::Relaxed);
            video.shared.playing.store(motion, Ordering::Relaxed);
            video.refresh();
            if motion {
                ctx.request_repaint_after(Duration::from_millis(33));
            }
            return;
        }
        if let Some(preview) = self.preview.as_mut() {
            let animated = preview.frames.len() > 1;
            if motion && animated {
                preview.elapsed += real_dt * speed;
                let mut changed = false;
                for _ in 0..preview.frames.len().max(1) {
                    let duration = preview.frames[preview.current].duration.max(0.02);
                    if preview.elapsed < duration {
                        break;
                    }
                    preview.elapsed -= duration;
                    preview.current = (preview.current + 1) % preview.frames.len();
                    changed = true;
                }
                if changed {
                    preview.texture.set(
                        preview.frames[preview.current].image.clone(),
                        egui::TextureOptions::LINEAR,
                    );
                }
                if animated {
                    ctx.request_repaint_after(Duration::from_millis(33));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_scene(
        &mut self,
        ctx: &egui::Context,
        frame: &mut eframe::Frame,
        motion: bool,
        speed: f32,
        real_dt: f32,
        spectrum: &[f32; fnmusic::spectrum::BANDS],
        pointer: Option<Pos2>,
        screen: Rect,
    ) {
        let Some(gl) = frame.gl().cloned() else {
            return;
        };
        let delta = if motion { real_dt * speed } else { 0.0 };
        if motion {
            self.time += delta;
        }
        let time = self.time;
        let target_pointer = pointer.map_or([0.0, 0.0], |pos| {
            let half_w = (screen.width() * 0.5).max(1.0);
            let half_h = (screen.height() * 0.5).max(1.0);
            [
                ((pos.x - screen.center().x) / half_w).clamp(-1.0, 1.0),
                ((screen.center().y - pos.y) / half_h).clamp(-1.0, 1.0),
            ]
        });
        self.pointer = target_pointer;
        let pointer_value = self.pointer;
        let mut previous_viewport = [0i32; 4];
        unsafe {
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut previous_viewport);
        }
        let outcome = {
            let Some(surface) = self.surface.as_ref() else {
                return;
            };
            let Some(renderer) = self.renderer.as_mut() else {
                return;
            };
            let width = surface.width;
            let height = surface.height;
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let needs = renderer.needs();
                if needs.pointer {
                    renderer.follow(pointer_value, if motion { real_dt } else { 0.0 });
                }
                if needs.daytime {
                    renderer.set_daytime(local_day_fraction());
                }
                if needs.audio {
                    let mut bins = [0.0f32; 64];
                    for (index, bin) in bins.iter_mut().enumerate() {
                        let start = index * spectrum.len() / 64;
                        let end = ((index + 1) * spectrum.len() / 64)
                            .max(start + 1)
                            .min(spectrum.len());
                        let peak = spectrum[start..end]
                            .iter()
                            .copied()
                            .fold(0.0f32, f32::max);
                        *bin = peak.clamp(0.0, 1.0);
                    }
                    renderer.set_spectrum(&bins, &bins);
                }
                let animated = renderer.animated();
                unsafe {
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(surface.framebuffer));
                    gl.viewport(0, 0, width as i32, height as i32);
                    renderer.animate(&gl, time, delta);
                    renderer.draw_timed(&gl, (width, height), Fit::Cover, time, delta);
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    gl.viewport(
                        previous_viewport[0],
                        previous_viewport[1],
                        previous_viewport[2],
                        previous_viewport[3],
                    );
                }
                animated
            }))
        };
        match outcome {
            Ok(animated) => {
                if motion && animated {
                    ctx.request_repaint_after(Duration::from_millis(33));
                }
            }
            Err(payload) => {
                unsafe {
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    gl.viewport(
                        previous_viewport[0],
                        previous_viewport[1],
                        previous_viewport[2],
                        previous_viewport[3],
                    );
                }
                let message = panic_message(payload.as_ref());
                crate::windows_app::log_line(
                    "panic.log",
                    &format!("[wallpaper] render_scene panic: {message}"),
                );
                if let Some(renderer) = self.renderer.take() {
                    if let Some(gl) = frame.gl() {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                            renderer.delete(gl);
                        }));
                    }
                }
                self.warning = Some(
                    "壁纸渲染异常，已停止显示该壁纸，可切换到其他壁纸或选择“不使用”。".into(),
                );
            }
        }
    }

    /// Paint the wallpaper texture on the background layer before the app panels.
    pub fn paint(&self, ctx: &egui::Context, screen: Rect, opacity: f32) {
        let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        if alpha == 0 {
            return;
        }
        // Premultiplied white: fading blends toward the window background instead of
        // brightening the remaining wallpaper (linear premultiply boost).
        let tint = Color32::from_rgba_premultiplied(alpha, alpha, alpha, alpha);
        let painter = ctx.layer_painter(egui::LayerId::background());
        if let (Some(surface), Some(_)) = (&self.surface, &self.renderer) {
            let texture_aspect = surface.width as f32 / surface.height as f32;
            let (u0, v0, u1, v1) = cover_uv(screen, texture_aspect);
            // FBO textures have their origin at the bottom in GL, while egui
            // treats the top of the UV rectangle as the top of the image.
            let uv = Rect::from_min_max(pos2(u0, v1), pos2(u1, v0));
            painter.image(surface.texture, screen, uv, tint);
        } else if let Some(video) = &self.video {
            let texture_aspect = video.width as f32 / video.height.max(1) as f32;
            let (u0, v0, u1, v1) = cover_uv(screen, texture_aspect);
            let uv = Rect::from_min_max(pos2(u0, v0), pos2(u1, v1));
            painter.image(video.texture.id(), screen, uv, tint);
        } else if let Some(preview) = &self.preview {
            let texture_aspect = preview.width as f32 / preview.height.max(1) as f32;
            let (u0, v0, u1, v1) = cover_uv(screen, texture_aspect);
            let uv = Rect::from_min_max(pos2(u0, v0), pos2(u1, v1));
            painter.image(preview.texture.id(), screen, uv, tint);
        }
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".into()
    }
}

fn cover_uv(screen: Rect, texture_aspect: f32) -> (f32, f32, f32, f32) {
    let screen_aspect = (screen.width() / screen.height().max(1.0)).max(0.01);
    if screen_aspect > texture_aspect {
        let visible = texture_aspect / screen_aspect;
        let pad = (1.0 - visible) * 0.5;
        (0.0, pad, 1.0, 1.0 - pad)
    } else {
        let visible = screen_aspect / texture_aspect;
        let pad = (1.0 - visible) * 0.5;
        (pad, 0.0, 1.0 - pad, 1.0)
    }
}

fn project_kind(folder: &Path) -> Option<String> {
    let bytes = std::fs::read(folder.join("project.json")).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(
        value
            .get("type")
            .and_then(|kind| kind.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase(),
    )
}

const VIDEO_FPS: f32 = 30.0;

fn find_ffmpeg() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("FNMUSIC_FFMPEG") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let exe = dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
            if exe.is_file() {
                return Some(exe);
            }
            #[cfg(windows)]
            {
                // PATH may only contain a cmd wrapper such as ffmpeg.cmd.
                let wrapper = dir.join("ffmpeg.cmd");
                if let Ok(text) = std::fs::read_to_string(&wrapper) {
                    let home = std::env::var("USERPROFILE").unwrap_or_default();
                    for piece in text.split('"') {
                        let expanded = piece.trim().replace("%USERPROFILE%", &home);
                        let candidate = PathBuf::from(expanded);
                        if candidate.is_file()
                            && candidate
                                .file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| name.eq_ignore_ascii_case("ffmpeg.exe"))
                        {
                            return Some(candidate);
                        }
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(home) = std::env::var_os("USERPROFILE") {
            let candidate = PathBuf::from(home)
                .join(".dsh")
                .join("tools")
                .join("ffmpeg")
                .join("bin")
                .join("ffmpeg.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        for candidate in [r"C:\ffmpeg\bin\ffmpeg.exe", r"D:\ComputerTools\ffmpeg\bin\ffmpeg.exe"] {
            let candidate = PathBuf::from(candidate);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn load_video(ctx: &egui::Context, folder: &Path) -> Result<VideoState, String> {
    let bytes = std::fs::read(folder.join("project.json"))
        .map_err(|_| "找不到 project.json".to_owned())?;
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("project.json 格式错误：{error}"))?;
    let mut file = value
        .get("file")
        .and_then(|file| file.as_str())
        .map(str::trim)
        .filter(|file| !file.is_empty())
        .map(str::to_owned);
    if file.is_none() {
        file = std::fs::read_dir(folder).ok().and_then(|entries| {
            entries.flatten().find_map(|entry| {
                let path = entry.path();
                if !path.is_file() {
                    return None;
                }
                let extension = path.extension()?.to_str()?.to_ascii_lowercase();
                matches!(extension.as_str(), "mp4" | "webm" | "mov" | "mkv" | "avi")
                    .then(|| entry.file_name().to_string_lossy().into_owned())
            })
        });
    }
    let file = file.ok_or_else(|| "video 类型壁纸缺少视频文件名".to_owned())?;
    let relative = Path::new(&file);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err("视频文件路径无效".into());
    }
    let video_path = folder.join(relative);
    if !video_path.is_file() {
        return Err(format!("找不到视频文件：{file}"));
    }
    let ffmpeg = match find_ffmpeg() {
        Some(path) => path,
        None => {
            return Err("未找到 ffmpeg，无法播放视频壁纸（请安装 ffmpeg 并加入 PATH）".to_owned());
        }
    };
    let width = TARGET_WIDTH;
    let height = TARGET_HEIGHT;
    let filter = format!(
        "scale={width}:{height}:force_original_aspect_ratio=increase,crop={width}:{height}"
    );
    let mut command = Command::new(&ffmpeg);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-stream_loop",
            "-1",
            "-i",
        ])
        .arg(&video_path)
        .args([
            "-an",
            "-vf",
            &filter,
            "-r",
            "30",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(format!("启动 ffmpeg 失败：{error}"));
        }
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Err("无法读取 ffmpeg 输出".into());
    };
    let frame_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "视频尺寸过大".to_owned())?;
    let shared = Arc::new(VideoShared {
        frame: Mutex::new(None),
        version: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        playing: AtomicBool::new(true),
        speed_bits: AtomicU32::new(1.0f32.to_bits()),
    });
    let process = Arc::new(Mutex::new(child));
    let thread_shared = Arc::clone(&shared);
    let thread_process = Arc::clone(&process);
    let handle = thread::Builder::new()
        .name("fnmusic-video-wallpaper".into())
        .spawn(move || {
            let mut buffer = vec![0u8; frame_bytes];
            let mut first = true;
            while !thread_shared.stop.load(Ordering::Relaxed) {
                if !first && !thread_shared.playing.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(15));
                    continue;
                }
                if stdout.read_exact(&mut buffer).is_err() {
                    break;
                }
                let frame = Arc::new(std::mem::replace(&mut buffer, Vec::new()));
                let previous = thread_shared
                    .frame
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.replace(frame));
                thread_shared.version.fetch_add(1, Ordering::AcqRel);
                if let Some(previous) = previous {
                    match Arc::try_unwrap(previous) {
                        Ok(bytes) => buffer = bytes,
                        Err(_) => buffer = vec![0u8; frame_bytes],
                    }
                }
                if buffer.len() != frame_bytes {
                    buffer.resize(frame_bytes, 0);
                }
                first = false;
                let speed = f32::from_bits(thread_shared.speed_bits.load(Ordering::Relaxed))
                    .clamp(0.1, 3.0);
                let until = Instant::now() + Duration::from_secs_f32(1.0 / (VIDEO_FPS * speed));
                while Instant::now() < until {
                    if thread_shared.stop.load(Ordering::Relaxed)
                        || !thread_shared.playing.load(Ordering::Relaxed)
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(4));
                }
            }
            if let Ok(mut child) = thread_process.lock() {
                let _ = child.kill();
                let _ = child.wait();
            }
        })
        .map_err(|error| format!("启动视频解码线程失败：{error}"))?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while shared.version.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if shared.version.load(Ordering::Acquire) == 0 {
        shared.stop.store(true, Ordering::Relaxed);
        if let Ok(mut child) = process.lock() {
            let _ = child.kill();
        }
        let _ = handle.join();
        return Err("视频壁纸解码失败：ffmpeg 未输出画面".into());
    }
    let texture = ctx.load_texture(
        "fnmusic-video-wallpaper",
        egui::ColorImage::new([1, 1], Color32::TRANSPARENT),
        egui::TextureOptions::LINEAR,
    );
    let mut state = VideoState {
        texture,
        width,
        height,
        shared,
        process,
        thread: Some(handle),
        version: 0,
    };
    state.refresh();
    Ok(state)
}
fn load_preview(ctx: &egui::Context, folder: &Path) -> Result<PreviewState, String> {
    let mut candidates = Vec::new();
    if let Ok(bytes) = std::fs::read(folder.join("project.json"))
        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(name) = value.get("preview").and_then(|preview| preview.as_str())
    {
        candidates.push(name.trim().to_owned());
    }
    for name in [
        "preview.gif",
        "preview.webp",
        "preview.apng",
        "preview.png",
        "preview.jpg",
        "preview.jpeg",
    ] {
        candidates.push(name.to_owned());
    }
    let path = candidates
        .into_iter()
        .filter(|name| !name.is_empty())
        .map(|name| folder.join(name))
        .find(|path| path.is_file())
        .ok_or_else(|| "找不到壁纸预览文件".to_string())?;
    let mut frames = Vec::new();
    let is_gif = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"));
    if is_gif
        && let Ok(file) = File::open(&path)
        && let Ok(decoder) = image::codecs::gif::GifDecoder::new(BufReader::new(file))
        && let Ok(decoded) = decoder.into_frames().collect_frames()
    {
        for frame in decoded {
            let (num, den) = frame.delay().numer_denom_ms();
            let duration = (num as f32 / den.max(1) as f32 / 1000.0).max(0.02);
            let buffer = frame.into_buffer();
            let (width, height) = buffer.dimensions();
            if width == 0 || height == 0 {
                continue;
            }
            frames.push(PreviewFrame {
                image: egui::ColorImage::from_rgba_unmultiplied(
                    [width as usize, height as usize],
                    buffer.as_raw(),
                ),
                duration,
            });
            if frames.len() >= 600 {
                break;
            }
        }
    }
    if frames.is_empty() {
        let bytes = std::fs::read(&path).map_err(|e| format!("读取壁纸预览失败：{e}"))?;
        let image = image::load_from_memory(&bytes)
            .map_err(|e| format!("壁纸预览无法解码：{e}"))?
            .to_rgba8();
        let (width, height) = image.dimensions();
        if width == 0 || height == 0 {
            return Err("壁纸预览尺寸无效".into());
        }
        frames.push(PreviewFrame {
            image: egui::ColorImage::from_rgba_unmultiplied(
                [width as usize, height as usize],
                image.as_raw(),
            ),
            duration: 1.0,
        });
    }
    let width = frames[0].image.size[0] as u32;
    let height = frames[0].image.size[1] as u32;
    let texture = ctx.load_texture(
        "fnmusic-wallpaper-preview",
        frames[0].image.clone(),
        egui::TextureOptions::LINEAR,
    );
    Ok(PreviewState {
        frames,
        current: 0,
        elapsed: 0.0,
        texture,
        width,
        height,
    })
}

fn load_project(
    folder: &Path,
    assets: Option<&Path>,
    gl: &glow::Context,
) -> Result<(Renderer, Option<apolline_scene::Stage>), String> {
    if !folder.is_dir() {
        return Err(format!("壁纸文件夹不存在：{}", folder.display()));
    }
    let project_json = folder.join("project.json");
    let bytes = std::fs::read(&project_json).map_err(|_| {
        format!(
            "找不到 project.json，请确认“{}”是 Wallpaper Engine 壁纸文件夹",
            folder.file_name().and_then(|name| name.to_str()).unwrap_or("?")
        )
    })?;
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("project.json 格式错误：{e}"))?;
    let kind = value
        .get("type")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim();
    let kind_lower = kind.to_ascii_lowercase();
    if kind_lower != "scene" {
        let label = match kind_lower.as_str() {
            "video" => "视频",
            "web" => "网页",
            "" => "未知",
            _ => kind,
        };
        return Err(format!(
            "暂不支持{label}类型壁纸（当前支持 scene 场景与 video 视频壁纸）"
        ));
    }
    let project = Project::open(folder, assets).map_err(|e| format!("打开壁纸失败：{e}"))?;
    let prepared = match project.prepare_pointed() {
        Ok(prepared) => prepared,
        Err(strict_error) => project.prepare_partial().map_err(|partial_error| {
            format!("场景不受支持或文件损坏：{strict_error}；降级渲染失败：{partial_error}")
        })?,
    };
    let stage = prepared
        .stage()
        .map_err(|e| format!("加载场景脚本失败：{e}"))?;
    let renderer = unsafe { Renderer::new(gl, &prepared.scene, &prepared.layers) }
        .map_err(|e| format!("创建壁纸渲染器失败：{e}"))?;
    Ok((renderer, stage))
}

fn local_day_fraction() -> f32 {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::GetLocalTime;
        let time = unsafe { GetLocalTime() };
        let seconds = time.wHour as f32 * 3600.0
            + time.wMinute as f32 * 60.0
            + time.wSecond as f32
            + time.wMilliseconds as f32 / 1000.0;
        (seconds / 86_400.0).rem_euclid(1.0)
    }
    #[cfg(not(windows))]
    {
        0.5
    }
}

pub fn scan_wallpapers(dir: &Path) -> Vec<WallpaperEntry> {
    let mut entries = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return entries;
    };
    for item in read_dir.flatten() {
        if !item.path().is_dir() {
            continue;
        }
        let folder = item.file_name().to_string_lossy().into_owned();
        if folder.starts_with('.') {
            continue;
        }
        let project_json = item.path().join("project.json");
        if !project_json.is_file() {
            continue;
        }
        let (title, kind) = std::fs::read(&project_json)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .map(|value| {
                (
                    value
                        .get("title")
                        .and_then(|title| title.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    value
                        .get("type")
                        .and_then(|kind| kind.as_str())
                        .unwrap_or("")
                        .to_owned(),
                )
            })
            .unwrap_or_default();
        entries.push(WallpaperEntry { folder, title, kind });
    }
    entries.sort_by(|a, b| {
        let a_key = a.folder.to_lowercase();
        let b_key = b.folder.to_lowercase();
        a_key.cmp(&b_key).then_with(|| a.folder.cmp(&b.folder))
    });
    entries
}

/// Locate Wallpaper Engine's shared `assets` folder through Steam's library list.
pub fn find_wallpaper_engine_assets() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("FNMUSIC_WALLPAPER_ENGINE_ASSETS") {
        let path = PathBuf::from(path);
        if path.join("shaders").is_dir() || path.is_dir() {
            return Some(path);
        }
    }
    let mut roots = Vec::new();
    let mut steam_paths = Vec::new();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if let Ok(output) = Command::new("reg")
            .args(["query", r"HKCU\Software\Valve\Steam", "/v", "SteamPath"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines() {
                if let Some((_, value)) = line.split_once("REG_SZ") {
                    let value = value.trim().trim_matches('"').replace('/', "\\");
                    if !value.is_empty() {
                        steam_paths.push(PathBuf::from(value));
                    }
                }
            }
        }
    }
    for candidate in [
        r"C:\Program Files (x86)\Steam",
        r"C:\Program Files\Steam",
        r"D:\Steam",
        r"E:\Steam",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_dir() {
            steam_paths.push(path);
        }
    }
    for steam in &steam_paths {
        if !roots.contains(steam) {
            roots.push(steam.clone());
        }
        let vdf = steam.join("steamapps").join("libraryfolders.vdf");
        if let Ok(text) = std::fs::read_to_string(vdf) {
            for line in text.lines() {
                let trimmed = line.trim();
                if !trimmed.starts_with("\"path\"") {
                    continue;
                }
                let mut parts = trimmed.split('"').filter(|part| !part.is_empty());
                let _key = parts.next();
                if let Some(value) = parts.next() {
                    let path = PathBuf::from(value.replace("\\\\", "\\"));
                    if path.is_dir() && !roots.contains(&path) {
                        roots.push(path);
                    }
                }
            }
        }
    }
    for root in roots {
        let assets = root
            .join("steamapps")
            .join("common")
            .join("wallpaper_engine")
            .join("assets");
        if assets.is_dir() {
            return Some(assets);
        }
    }
    None
}

pub fn open_folder(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("explorer")
            .arg(path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}
