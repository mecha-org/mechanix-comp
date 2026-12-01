//! `CompRenderer`: the one renderer type the compositor draws with, either
//! GLES or the etnaviv 2D core. Every smithay renderer trait the compositor
//! needs is implemented by dispatch on the variant; a texture or framebuffer
//! of the other variant is an error (`CompError::Mismatch`).

use smithay::backend::SwapBuffersError;
use smithay::backend::allocator::Fourcc;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::drm::DrmNode;
use smithay::backend::egl::{EGLDevice, EGLSurface};
use smithay::backend::renderer::etna::{
    EtnaBuffer, EtnaError, EtnaFrame, EtnaMapping, EtnaRenderer, EtnaTarget, EtnaTexture,
};
use smithay::backend::renderer::gles::{
    Capability, GlesError, GlesFrame, GlesMapping, GlesRenderer, GlesTarget, GlesTexture,
};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{
    Bind, Blit, Color32F, ContextId, DebugFlags, ExportMem, Frame, ImportDma, ImportDmaWl,
    ImportMem, ImportMemWl, Offscreen, Renderer, RendererSuper, Texture, TextureFilter,
    TextureMapping,
};
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_shm};
use smithay::utils::{Buffer as BufferCoords, Physical, Rectangle, Size, Transform};
use smithay::wayland::compositor::SurfaceData;

/// The compositor's renderer: GLES (EGL) or the etnaviv 2D core.
// One instance for the compositor's lifetime; boxing would only add a hop.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum CompRenderer {
    Gles(GlesRenderer),
    Etna(EtnaRenderer),
}

/// A texture imported by either renderer.
#[derive(Debug, Clone)]
pub enum CompTexture {
    Gles(GlesTexture),
    Etna(EtnaTexture),
}

/// A bound render target.
#[derive(Debug)]
pub enum CompFramebuffer<'b> {
    Gles(GlesTarget<'b>),
    Etna(EtnaTarget<'b>),
}

/// A frame in progress.
#[derive(Debug)]
pub enum CompFrame<'f, 'b> {
    Gles(GlesFrame<'f, 'b>),
    Etna(EtnaFrame<'f, 'b>),
}

/// An offscreen render target (shm capture).
#[derive(Debug)]
pub enum CompOffscreen {
    Gles(GlesTexture),
    Etna(EtnaBuffer),
}

/// Pixels read back from a framebuffer or texture.
#[derive(Debug)]
pub enum CompMapping {
    Gles(GlesMapping),
    Etna(EtnaMapping),
}

#[derive(Debug, thiserror::Error)]
pub enum CompError {
    #[error(transparent)]
    Gles(#[from] GlesError),
    #[error(transparent)]
    Etna(#[from] EtnaError),
    /// A texture, framebuffer or mapping from the other renderer variant.
    #[error("renderer object belongs to the other renderer")]
    Mismatch,
}

impl From<CompError> for SwapBuffersError {
    fn from(err: CompError) -> Self {
        match err {
            CompError::Gles(err) => err.into(),
            CompError::Etna(err) => err.into(),
            CompError::Mismatch => SwapBuffersError::ContextLost(Box::new(CompError::Mismatch)),
        }
    }
}

impl From<GlesRenderer> for CompRenderer {
    fn from(renderer: GlesRenderer) -> Self {
        CompRenderer::Gles(renderer)
    }
}

impl CompRenderer {
    /// Formats the renderer can render into (dma-buf targets).
    pub fn render_formats(&self) -> FormatSet {
        match self {
            CompRenderer::Gles(r) => r.egl_context().dmabuf_render_formats().clone(),
            CompRenderer::Etna(r) => r.render_formats(),
        }
    }

    /// The render node the renderer opened (kmsro: not the display GPU's node).
    pub fn render_node(&self) -> Option<DrmNode> {
        match self {
            CompRenderer::Gles(r) => EGLDevice::device_for_display(r.egl_context().display())
                .ok()
                .and_then(|device| device.try_get_render_node().ok().flatten()),
            CompRenderer::Etna(r) => r.drm_node(),
        }
    }

    /// Whether framebuffer-to-framebuffer `Blit` is supported.
    pub fn can_blit(&self) -> bool {
        match self {
            CompRenderer::Gles(r) => r.capabilities().contains(&Capability::Blit),
            CompRenderer::Etna(_) => true,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            CompRenderer::Gles(_) => "gles",
            CompRenderer::Etna(_) => "etna",
        }
    }
}

/// Which renderer to build at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererChoice {
    Gles,
    Etna,
}

/// Warning when `MECHANIX_RENDERER=etna` but there is no 2D core.
pub const WARN_ETNA_NO_CORE: &str = "MECHANIX_RENDERER=etna but no 2D core found: using gles";
/// Warning when `MECHANIX_RENDERER` holds anything else.
pub const WARN_NOT_UNDERSTOOD: &str =
    "MECHANIX_RENDERER not understood (want auto, gles or etna): using auto";

/// What `MECHANIX_RENDERER` asks for, after trimming and case folding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RendererRequest {
    Auto,
    Gles,
    Etna,
    /// Not understood: treated as `Auto` with a warning.
    Unknown,
}

fn parse_request(env: Option<&str>) -> RendererRequest {
    let value = env.map(str::trim).unwrap_or("");
    if value.is_empty() || value.eq_ignore_ascii_case("auto") {
        RendererRequest::Auto
    } else if value.eq_ignore_ascii_case("gles") {
        RendererRequest::Gles
    } else if value.eq_ignore_ascii_case("etna") {
        RendererRequest::Etna
    } else {
        RendererRequest::Unknown
    }
}

/// 2D core models (`chipModel`) `auto` picks etna on. Only the Comet's
/// GC520L has been validated; any other core needs `MECHANIX_RENDERER=etna`.
pub const VALIDATED_2D_MODELS: &[u32] = &[0x520];

/// Pick the renderer from `MECHANIX_RENDERER` (`env`) and the model of the
/// etnaviv 2D core found, if any. Returns the choice and the warning to log,
/// if any.
///
/// | env                     | 2D core       | choice | warning                 |
/// |-------------------------|---------------|--------|-------------------------|
/// | unset / empty / `auto`  | validated     | Etna   | none                    |
/// | unset / empty / `auto`  | not validated | Gles   | none                    |
/// | unset / empty / `auto`  | none          | Gles   | none                    |
/// | `gles`                  | any           | Gles   | none                    |
/// | `etna`                  | any model     | Etna   | none                    |
/// | `etna`                  | none          | Gles   | [`WARN_ETNA_NO_CORE`]   |
/// | anything else           | validated     | Etna   | [`WARN_NOT_UNDERSTOOD`] |
/// | anything else           | otherwise     | Gles   | [`WARN_NOT_UNDERSTOOD`] |
///
/// So `auto` means "the 2D core when it is one in [`VALIDATED_2D_MODELS`]":
/// boards without one (the 4a, the winit backend) or with an unvalidated core
/// stay on GLES.
pub fn choose_renderer(
    env: Option<&str>,
    core_model: Option<u32>,
) -> (RendererChoice, Option<&'static str>) {
    let auto = if core_model.is_some_and(is_validated) {
        RendererChoice::Etna
    } else {
        RendererChoice::Gles
    };
    match parse_request(env) {
        RendererRequest::Auto => (auto, None),
        RendererRequest::Gles => (RendererChoice::Gles, None),
        RendererRequest::Etna if core_model.is_some() => (RendererChoice::Etna, None),
        RendererRequest::Etna => (RendererChoice::Gles, Some(WARN_ETNA_NO_CORE)),
        RendererRequest::Unknown => (auto, Some(WARN_NOT_UNDERSTOOD)),
    }
}

fn is_validated(model: u32) -> bool {
    VALIDATED_2D_MODELS.contains(&model)
}

/// The info line naming the renderer [`choose_renderer`] picks and why.
pub fn renderer_selection_log(env: Option<&str>, core_model: Option<u32>) -> String {
    match (parse_request(env), core_model) {
        (RendererRequest::Auto | RendererRequest::Unknown, Some(model)) if is_validated(model) => {
            format!(
                "renderer: etna (auto: 2D core GC{model:X} found; MECHANIX_RENDERER=gles to override)"
            )
        }
        (RendererRequest::Auto | RendererRequest::Unknown, Some(model)) => format!(
            "renderer: gles (auto: 2D core GC{model:X} not validated; MECHANIX_RENDERER=etna to use it)"
        ),
        (RendererRequest::Auto | RendererRequest::Unknown, None) => {
            "renderer: gles (auto: no 2D core)".to_owned()
        }
        (RendererRequest::Gles, _) => "renderer: gles (MECHANIX_RENDERER=gles)".to_owned(),
        (RendererRequest::Etna, Some(_)) => "renderer: etna (MECHANIX_RENDERER=etna)".to_owned(),
        (RendererRequest::Etna, None) => {
            "renderer: gles (MECHANIX_RENDERER=etna but no 2D core)".to_owned()
        }
    }
}

/// Dispatch `$body` on both variants of `$value`, wrapping the inner error.
macro_rules! both {
    ($value:expr, $inner:ident => $body:expr) => {
        match $value {
            CompRenderer::Gles($inner) => $body.map_err(CompError::Gles),
            CompRenderer::Etna($inner) => $body.map_err(CompError::Etna),
        }
    };
}

impl Texture for CompTexture {
    fn width(&self) -> u32 {
        match self {
            CompTexture::Gles(t) => t.width(),
            CompTexture::Etna(t) => t.width(),
        }
    }
    fn height(&self) -> u32 {
        match self {
            CompTexture::Gles(t) => t.height(),
            CompTexture::Etna(t) => t.height(),
        }
    }
    fn size(&self) -> Size<i32, BufferCoords> {
        match self {
            CompTexture::Gles(t) => t.size(),
            CompTexture::Etna(t) => t.size(),
        }
    }
    fn format(&self) -> Option<Fourcc> {
        match self {
            CompTexture::Gles(t) => t.format(),
            CompTexture::Etna(t) => t.format(),
        }
    }
}

impl Texture for CompFramebuffer<'_> {
    fn width(&self) -> u32 {
        match self {
            CompFramebuffer::Gles(t) => t.width(),
            CompFramebuffer::Etna(t) => t.width(),
        }
    }
    fn height(&self) -> u32 {
        match self {
            CompFramebuffer::Gles(t) => t.height(),
            CompFramebuffer::Etna(t) => t.height(),
        }
    }
    fn size(&self) -> Size<i32, BufferCoords> {
        match self {
            CompFramebuffer::Gles(t) => t.size(),
            CompFramebuffer::Etna(t) => t.size(),
        }
    }
    fn format(&self) -> Option<Fourcc> {
        match self {
            CompFramebuffer::Gles(t) => t.format(),
            CompFramebuffer::Etna(t) => t.format(),
        }
    }
}

impl Texture for CompOffscreen {
    fn width(&self) -> u32 {
        match self {
            CompOffscreen::Gles(t) => t.width(),
            CompOffscreen::Etna(t) => t.width(),
        }
    }
    fn height(&self) -> u32 {
        match self {
            CompOffscreen::Gles(t) => t.height(),
            CompOffscreen::Etna(t) => t.height(),
        }
    }
    fn size(&self) -> Size<i32, BufferCoords> {
        match self {
            CompOffscreen::Gles(t) => t.size(),
            CompOffscreen::Etna(t) => t.size(),
        }
    }
    fn format(&self) -> Option<Fourcc> {
        match self {
            CompOffscreen::Gles(t) => t.format(),
            CompOffscreen::Etna(t) => t.format(),
        }
    }
}

impl Texture for CompMapping {
    fn width(&self) -> u32 {
        match self {
            CompMapping::Gles(t) => t.width(),
            CompMapping::Etna(t) => t.width(),
        }
    }
    fn height(&self) -> u32 {
        match self {
            CompMapping::Gles(t) => t.height(),
            CompMapping::Etna(t) => t.height(),
        }
    }
    fn size(&self) -> Size<i32, BufferCoords> {
        match self {
            CompMapping::Gles(t) => t.size(),
            CompMapping::Etna(t) => t.size(),
        }
    }
    fn format(&self) -> Option<Fourcc> {
        match self {
            CompMapping::Gles(t) => Texture::format(t),
            CompMapping::Etna(t) => Texture::format(t),
        }
    }
}

impl TextureMapping for CompMapping {
    fn flipped(&self) -> bool {
        match self {
            CompMapping::Gles(t) => t.flipped(),
            CompMapping::Etna(t) => t.flipped(),
        }
    }
    fn format(&self) -> Fourcc {
        match self {
            CompMapping::Gles(t) => TextureMapping::format(t),
            CompMapping::Etna(t) => TextureMapping::format(t),
        }
    }
}

impl Frame for CompFrame<'_, '_> {
    type Error = CompError;
    type TextureId = CompTexture;

    fn context_id(&self) -> ContextId<CompTexture> {
        match self {
            CompFrame::Gles(f) => Frame::context_id(f).map(),
            CompFrame::Etna(f) => Frame::context_id(f).map(),
        }
    }

    fn clear(&mut self, color: Color32F, at: &[Rectangle<i32, Physical>]) -> Result<(), CompError> {
        match self {
            CompFrame::Gles(f) => Ok(Frame::clear(f, color, at)?),
            CompFrame::Etna(f) => Ok(Frame::clear(f, color, at)?),
        }
    }

    fn draw_solid(
        &mut self,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        color: Color32F,
    ) -> Result<(), CompError> {
        match self {
            CompFrame::Gles(f) => Ok(Frame::draw_solid(f, dst, damage, color)?),
            CompFrame::Etna(f) => Ok(Frame::draw_solid(f, dst, damage, color)?),
        }
    }

    fn render_texture_from_to(
        &mut self,
        texture: &CompTexture,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        src_transform: Transform,
        alpha: f32,
    ) -> Result<(), CompError> {
        match (self, texture) {
            (CompFrame::Gles(f), CompTexture::Gles(t)) => Ok(Frame::render_texture_from_to(
                f,
                t,
                src,
                dst,
                damage,
                opaque_regions,
                src_transform,
                alpha,
            )?),
            (CompFrame::Etna(f), CompTexture::Etna(t)) => Ok(Frame::render_texture_from_to(
                f,
                t,
                src,
                dst,
                damage,
                opaque_regions,
                src_transform,
                alpha,
            )?),
            _ => Err(CompError::Mismatch),
        }
    }

    fn transformation(&self) -> Transform {
        match self {
            CompFrame::Gles(f) => Frame::transformation(f),
            CompFrame::Etna(f) => Frame::transformation(f),
        }
    }

    fn output_size(&self) -> Size<i32, Physical> {
        match self {
            CompFrame::Gles(f) => Frame::output_size(f),
            CompFrame::Etna(f) => Frame::output_size(f),
        }
    }

    fn wait(&mut self, sync: &SyncPoint) -> Result<(), CompError> {
        match self {
            CompFrame::Gles(f) => Ok(Frame::wait(f, sync)?),
            CompFrame::Etna(f) => Ok(Frame::wait(f, sync)?),
        }
    }

    fn finish(self) -> Result<SyncPoint, CompError> {
        match self {
            CompFrame::Gles(f) => Ok(Frame::finish(f)?),
            CompFrame::Etna(f) => Ok(Frame::finish(f)?),
        }
    }
}

impl RendererSuper for CompRenderer {
    type Error = CompError;
    type TextureId = CompTexture;
    type Framebuffer<'buffer> = CompFramebuffer<'buffer>;
    type Frame<'frame, 'buffer>
        = CompFrame<'frame, 'buffer>
    where
        'buffer: 'frame,
        Self: 'frame;
}

impl Renderer for CompRenderer {
    fn context_id(&self) -> ContextId<CompTexture> {
        match self {
            CompRenderer::Gles(r) => r.context_id().map(),
            CompRenderer::Etna(r) => r.context_id().map(),
        }
    }

    fn downscale_filter(&mut self, filter: TextureFilter) -> Result<(), CompError> {
        both!(self, r => r.downscale_filter(filter))
    }

    fn upscale_filter(&mut self, filter: TextureFilter) -> Result<(), CompError> {
        both!(self, r => r.upscale_filter(filter))
    }

    fn set_debug_flags(&mut self, flags: DebugFlags) {
        match self {
            CompRenderer::Gles(r) => r.set_debug_flags(flags),
            CompRenderer::Etna(r) => r.set_debug_flags(flags),
        }
    }

    fn debug_flags(&self) -> DebugFlags {
        match self {
            CompRenderer::Gles(r) => r.debug_flags(),
            CompRenderer::Etna(r) => r.debug_flags(),
        }
    }

    fn render<'frame, 'buffer>(
        &'frame mut self,
        framebuffer: &'frame mut CompFramebuffer<'buffer>,
        output_size: Size<i32, Physical>,
        dst_transform: Transform,
    ) -> Result<CompFrame<'frame, 'buffer>, CompError>
    where
        'buffer: 'frame,
    {
        match (self, framebuffer) {
            (CompRenderer::Gles(r), CompFramebuffer::Gles(fb)) => {
                Ok(CompFrame::Gles(r.render(fb, output_size, dst_transform)?))
            }
            (CompRenderer::Etna(r), CompFramebuffer::Etna(fb)) => {
                Ok(CompFrame::Etna(r.render(fb, output_size, dst_transform)?))
            }
            _ => Err(CompError::Mismatch),
        }
    }

    fn wait(&mut self, sync: &SyncPoint) -> Result<(), CompError> {
        both!(self, r => r.wait(sync))
    }

    fn cleanup_texture_cache(&mut self) -> Result<(), CompError> {
        both!(self, r => r.cleanup_texture_cache())
    }

    fn invalidate_caches(&mut self) -> Result<(), CompError> {
        both!(self, r => r.invalidate_caches())
    }
}

impl ImportMem for CompRenderer {
    fn import_memory(
        &mut self,
        data: &[u8],
        format: Fourcc,
        size: Size<i32, BufferCoords>,
        flipped: bool,
    ) -> Result<CompTexture, CompError> {
        match self {
            CompRenderer::Gles(r) => Ok(CompTexture::Gles(
                r.import_memory(data, format, size, flipped)?,
            )),
            CompRenderer::Etna(r) => Ok(CompTexture::Etna(
                r.import_memory(data, format, size, flipped)?,
            )),
        }
    }

    fn update_memory(
        &mut self,
        texture: &CompTexture,
        data: &[u8],
        region: Rectangle<i32, BufferCoords>,
    ) -> Result<(), CompError> {
        match (self, texture) {
            (CompRenderer::Gles(r), CompTexture::Gles(t)) => Ok(r.update_memory(t, data, region)?),
            (CompRenderer::Etna(r), CompTexture::Etna(t)) => Ok(r.update_memory(t, data, region)?),
            _ => Err(CompError::Mismatch),
        }
    }

    fn mem_formats(&self) -> Box<dyn Iterator<Item = Fourcc>> {
        match self {
            CompRenderer::Gles(r) => r.mem_formats(),
            CompRenderer::Etna(r) => r.mem_formats(),
        }
    }
}

impl ImportMemWl for CompRenderer {
    fn import_shm_buffer(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
        surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoords>],
    ) -> Result<CompTexture, CompError> {
        match self {
            CompRenderer::Gles(r) => Ok(CompTexture::Gles(
                r.import_shm_buffer(buffer, surface, damage)?,
            )),
            CompRenderer::Etna(r) => Ok(CompTexture::Etna(
                r.import_shm_buffer(buffer, surface, damage)?,
            )),
        }
    }

    fn shm_formats(&self) -> Box<dyn Iterator<Item = wl_shm::Format>> {
        match self {
            CompRenderer::Gles(r) => r.shm_formats(),
            CompRenderer::Etna(r) => r.shm_formats(),
        }
    }
}

impl ImportDma for CompRenderer {
    fn dmabuf_formats(&self) -> FormatSet {
        match self {
            CompRenderer::Gles(r) => r.dmabuf_formats(),
            CompRenderer::Etna(r) => r.dmabuf_formats(),
        }
    }

    fn import_dmabuf(
        &mut self,
        dmabuf: &Dmabuf,
        damage: Option<&[Rectangle<i32, BufferCoords>]>,
    ) -> Result<CompTexture, CompError> {
        match self {
            CompRenderer::Gles(r) => Ok(CompTexture::Gles(r.import_dmabuf(dmabuf, damage)?)),
            CompRenderer::Etna(r) => Ok(CompTexture::Etna(r.import_dmabuf(dmabuf, damage)?)),
        }
    }
}

impl ImportDmaWl for CompRenderer {
    fn import_dma_buffer(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
        surface: Option<&SurfaceData>,
        damage: &[Rectangle<i32, BufferCoords>],
    ) -> Result<CompTexture, CompError> {
        match self {
            CompRenderer::Gles(r) => Ok(CompTexture::Gles(
                r.import_dma_buffer(buffer, surface, damage)?,
            )),
            CompRenderer::Etna(r) => Ok(CompTexture::Etna(
                r.import_dma_buffer(buffer, surface, damage)?,
            )),
        }
    }
}

impl Bind<Dmabuf> for CompRenderer {
    fn bind<'a>(&mut self, dmabuf: &'a mut Dmabuf) -> Result<CompFramebuffer<'a>, CompError> {
        match self {
            CompRenderer::Gles(r) => Ok(CompFramebuffer::Gles(r.bind(dmabuf)?)),
            CompRenderer::Etna(r) => Ok(CompFramebuffer::Etna(r.bind(dmabuf)?)),
        }
    }

    fn supported_formats(&self) -> Option<FormatSet> {
        match self {
            CompRenderer::Gles(r) => Bind::<Dmabuf>::supported_formats(r),
            CompRenderer::Etna(r) => Bind::<Dmabuf>::supported_formats(r),
        }
    }
}

impl Bind<EGLSurface> for CompRenderer {
    fn bind<'a>(&mut self, surface: &'a mut EGLSurface) -> Result<CompFramebuffer<'a>, CompError> {
        match self {
            CompRenderer::Gles(r) => Ok(CompFramebuffer::Gles(r.bind(surface)?)),
            CompRenderer::Etna(_) => Err(CompError::Mismatch),
        }
    }

    fn supported_formats(&self) -> Option<FormatSet> {
        match self {
            CompRenderer::Gles(r) => Bind::<EGLSurface>::supported_formats(r),
            CompRenderer::Etna(_) => None,
        }
    }
}

impl Offscreen<CompOffscreen> for CompRenderer {
    fn create_buffer(
        &mut self,
        format: Fourcc,
        size: Size<i32, BufferCoords>,
    ) -> Result<CompOffscreen, CompError> {
        match self {
            CompRenderer::Gles(r) => Ok(CompOffscreen::Gles(
                Offscreen::<GlesTexture>::create_buffer(r, format, size)?,
            )),
            CompRenderer::Etna(r) => Ok(CompOffscreen::Etna(
                Offscreen::<EtnaBuffer>::create_buffer(r, format, size)?,
            )),
        }
    }
}

impl Bind<CompOffscreen> for CompRenderer {
    fn bind<'a>(
        &mut self,
        target: &'a mut CompOffscreen,
    ) -> Result<CompFramebuffer<'a>, CompError> {
        match (self, target) {
            (CompRenderer::Gles(r), CompOffscreen::Gles(t)) => {
                Ok(CompFramebuffer::Gles(r.bind(t)?))
            }
            (CompRenderer::Etna(r), CompOffscreen::Etna(t)) => {
                Ok(CompFramebuffer::Etna(r.bind(t)?))
            }
            _ => Err(CompError::Mismatch),
        }
    }

    fn supported_formats(&self) -> Option<FormatSet> {
        match self {
            CompRenderer::Gles(r) => Bind::<GlesTexture>::supported_formats(r),
            CompRenderer::Etna(r) => Bind::<EtnaBuffer>::supported_formats(r),
        }
    }
}

impl ExportMem for CompRenderer {
    type TextureMapping = CompMapping;

    fn copy_framebuffer(
        &mut self,
        target: &CompFramebuffer<'_>,
        region: Rectangle<i32, BufferCoords>,
        format: Fourcc,
    ) -> Result<CompMapping, CompError> {
        match (self, target) {
            (CompRenderer::Gles(r), CompFramebuffer::Gles(fb)) => {
                Ok(CompMapping::Gles(r.copy_framebuffer(fb, region, format)?))
            }
            (CompRenderer::Etna(r), CompFramebuffer::Etna(fb)) => {
                Ok(CompMapping::Etna(r.copy_framebuffer(fb, region, format)?))
            }
            _ => Err(CompError::Mismatch),
        }
    }

    fn copy_texture(
        &mut self,
        texture: &CompTexture,
        region: Rectangle<i32, BufferCoords>,
        format: Fourcc,
    ) -> Result<CompMapping, CompError> {
        match (self, texture) {
            (CompRenderer::Gles(r), CompTexture::Gles(t)) => {
                Ok(CompMapping::Gles(r.copy_texture(t, region, format)?))
            }
            (CompRenderer::Etna(r), CompTexture::Etna(t)) => {
                Ok(CompMapping::Etna(r.copy_texture(t, region, format)?))
            }
            _ => Err(CompError::Mismatch),
        }
    }

    fn can_read_texture(&mut self, texture: &CompTexture) -> Result<bool, CompError> {
        match (self, texture) {
            (CompRenderer::Gles(r), CompTexture::Gles(t)) => Ok(r.can_read_texture(t)?),
            (CompRenderer::Etna(r), CompTexture::Etna(t)) => Ok(r.can_read_texture(t)?),
            _ => Err(CompError::Mismatch),
        }
    }

    fn map_texture<'a>(&mut self, mapping: &'a CompMapping) -> Result<&'a [u8], CompError> {
        match (self, mapping) {
            (CompRenderer::Gles(r), CompMapping::Gles(m)) => Ok(r.map_texture(m)?),
            (CompRenderer::Etna(r), CompMapping::Etna(m)) => Ok(r.map_texture(m)?),
            _ => Err(CompError::Mismatch),
        }
    }
}

impl Blit for CompRenderer {
    fn blit(
        &mut self,
        from: &CompFramebuffer<'_>,
        to: &mut CompFramebuffer<'_>,
        src: Rectangle<i32, Physical>,
        dst: Rectangle<i32, Physical>,
        filter: TextureFilter,
    ) -> Result<SyncPoint, CompError> {
        match (self, from, to) {
            (CompRenderer::Gles(r), CompFramebuffer::Gles(from), CompFramebuffer::Gles(to)) => {
                Ok(r.blit(from, to, src, dst, filter)?)
            }
            (CompRenderer::Etna(r), CompFramebuffer::Etna(from), CompFramebuffer::Etna(to)) => {
                Ok(r.blit(from, to, src, dst, filter)?)
            }
            _ => Err(CompError::Mismatch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::SwapBuffersError;

    #[test]
    fn mismatch_maps_to_context_lost() {
        assert!(matches!(
            SwapBuffersError::from(CompError::Mismatch),
            SwapBuffersError::ContextLost(_)
        ));
    }

    const GC520: Option<u32> = Some(0x520);
    const GC320: Option<u32> = Some(0x320);
    const AUTO_ENVS: [Option<&str>; 4] = [None, Some("auto"), Some(""), Some(" Auto ")];

    #[test]
    fn auto_with_validated_core_is_etna() {
        for env in AUTO_ENVS {
            assert_eq!(
                choose_renderer(env, GC520),
                (RendererChoice::Etna, None),
                "{env:?}"
            );
        }
    }

    #[test]
    fn auto_with_unvalidated_core_is_gles() {
        for env in AUTO_ENVS {
            assert_eq!(
                choose_renderer(env, GC320),
                (RendererChoice::Gles, None),
                "{env:?}"
            );
        }
    }

    #[test]
    fn auto_without_core_is_gles() {
        // The 4a and every board without an etnaviv 2D core.
        for env in AUTO_ENVS {
            assert_eq!(
                choose_renderer(env, None),
                (RendererChoice::Gles, None),
                "{env:?}"
            );
        }
    }

    #[test]
    fn explicit_gles_wins() {
        for core in [GC520, GC320, None] {
            assert_eq!(
                choose_renderer(Some("gles"), core),
                (RendererChoice::Gles, None),
                "{core:?}"
            );
            assert_eq!(
                choose_renderer(Some(" GLES "), core),
                (RendererChoice::Gles, None),
                "{core:?}"
            );
        }
    }

    #[test]
    fn etna_with_any_core_chooses_etna() {
        for core in [GC520, GC320] {
            assert_eq!(
                choose_renderer(Some(" ETNA "), core),
                (RendererChoice::Etna, None),
                "{core:?}"
            );
        }
    }

    #[test]
    fn etna_without_core_falls_back_with_warning() {
        assert_eq!(
            choose_renderer(Some("etna"), None),
            (
                RendererChoice::Gles,
                Some("MECHANIX_RENDERER=etna but no 2D core found: using gles")
            )
        );
    }

    #[test]
    fn garbage_is_auto_with_warning() {
        let warning =
            Some("MECHANIX_RENDERER not understood (want auto, gles or etna): using auto");
        assert_eq!(
            choose_renderer(Some("vulkan"), GC520),
            (RendererChoice::Etna, warning)
        );
        assert_eq!(
            choose_renderer(Some("vulkan"), GC320),
            (RendererChoice::Gles, warning)
        );
        assert_eq!(
            choose_renderer(Some("vulkan"), None),
            (RendererChoice::Gles, warning)
        );
    }

    #[test]
    fn validated_models_is_gc520_only() {
        assert_eq!(VALIDATED_2D_MODELS, &[0x520]);
    }

    #[test]
    fn selection_log_names_choice_and_reason() {
        let etna_gc520 =
            "renderer: etna (auto: 2D core GC520 found; MECHANIX_RENDERER=gles to override)";
        let gles_gc320 =
            "renderer: gles (auto: 2D core GC320 not validated; MECHANIX_RENDERER=etna to use it)";
        assert_eq!(renderer_selection_log(None, GC520), etna_gc520);
        assert_eq!(renderer_selection_log(Some("auto"), GC320), gles_gc320);
        assert_eq!(
            renderer_selection_log(Some("auto"), None),
            "renderer: gles (auto: no 2D core)"
        );
        assert_eq!(
            renderer_selection_log(Some("gles"), GC520),
            "renderer: gles (MECHANIX_RENDERER=gles)"
        );
        for core in [GC520, GC320] {
            assert_eq!(
                renderer_selection_log(Some("etna"), core),
                "renderer: etna (MECHANIX_RENDERER=etna)"
            );
        }
        assert_eq!(
            renderer_selection_log(Some("etna"), None),
            "renderer: gles (MECHANIX_RENDERER=etna but no 2D core)"
        );
        assert_eq!(renderer_selection_log(Some("vulkan"), GC520), etna_gc520);
        assert_eq!(renderer_selection_log(Some("vulkan"), GC320), gles_gc320);
    }

    #[test]
    fn selection_log_always_matches_choice() {
        for env in [
            None,
            Some("auto"),
            Some("gles"),
            Some("etna"),
            Some("vulkan"),
        ] {
            for core in [GC520, GC320, None] {
                let (choice, _) = choose_renderer(env, core);
                let want = match choice {
                    RendererChoice::Etna => "renderer: etna ",
                    RendererChoice::Gles => "renderer: gles ",
                };
                let log = renderer_selection_log(env, core);
                assert!(log.starts_with(want), "{env:?} {core:?}: {log}");
            }
        }
    }

    #[test]
    fn texture_is_clone_send_static() {
        fn check<T: Clone + Send + 'static>() {}
        check::<CompTexture>();
    }
}
