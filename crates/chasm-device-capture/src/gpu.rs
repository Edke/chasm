//! Drawing a framebuffer into upright surfaces.

use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferCreateWithIOSurface,
    CVPixelBufferGetIOSurface, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey,
};
use objc2_foundation::{NSError, NSString};
use objc2_io_surface::IOSurfaceRef;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder as _, MTLCommandQueue,
    MTLComputeCommandEncoder as _, MTLComputePipelineState, MTLCreateSystemDefaultDevice,
    MTLDevice, MTLFunction, MTLLibrary, MTLOrigin, MTLPixelFormat, MTLRegion, MTLSize,
    MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};

use crate::external::PixelFormat;
use crate::geometry::Orientation;
use crate::simulator::{Framebuffer, Missing};
use crate::wire;

pub type Texture = Retained<ProtocolObject<dyn MTLTexture>>;
type Pipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;

/// `struct Params` of convert.metal.
#[repr(C)]
struct Params {
    size: [u32; 2],
    orientation: u32,
    luma_scale: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Full-range NV12 with this many luma samples to a pixel, each way.
    Nv12 {
        luma_scale: u32,
    },
    Bgra,
}

/// An upright picture's size, in screen pixels.
pub type Size = (u32, u32);

/// A surface to draw into, shared with whoever is given a right to it.
pub struct Canvas {
    pub surface: CFRetained<IOSurfaceRef>,
    planes: Vec<Texture>,
    layout: Layout,
    size: Size,
}

// SAFETY: IOSurfaces and Metal textures may be used from any thread. What is
// drawn into one, and when, is the pool's concern (`Canvas::in_use`).
unsafe impl Send for Canvas {}
// SAFETY: as above.
unsafe impl Sync for Canvas {}

impl Canvas {
    /// Whether any process has the picture wrapped in a pixel buffer or a
    /// texture that may still be read.
    pub fn in_use(&self) -> bool {
        self.surface.is_in_use()
    }

    /// Its planes, to be written to.
    pub fn planes(&self) -> &[Texture] {
        &self.planes
    }

    /// The picture as CoreVideo passes it around. It counts as a use of the
    /// surface while it lives.
    pub fn pixel_buffer(&self) -> Option<CFRetained<CVPixelBuffer>> {
        wrap(&self.surface)
    }
}

/// A pixel buffer over a surface.
pub fn wrap(surface: &IOSurfaceRef) -> Option<CFRetained<CVPixelBuffer>> {
    let mut buffer = std::ptr::null_mut();
    // SAFETY: a valid out pointer; a success gives a reference.
    unsafe {
        CVPixelBufferCreateWithIOSurface(None, surface, None, NonNull::from(&mut buffer));
        NonNull::new(buffer).map(|buffer| CFRetained::from_raw(buffer))
    }
}

/// A framebuffer as the GPU reads it.
pub enum Source {
    /// Zero-copy iOS Simulator `IOSurface` backing.
    Surface {
        framebuffer: Framebuffer,
        texture: Texture,
    },
    /// CPU/MMAP pixel frames uploaded into ping-pong shared Metal textures so
    /// an upload never races an in-flight compute pass.
    Uploaded {
        textures: [Texture; 2],
        active: usize,
        size: Size,
        format: PixelFormat,
        seed: u32,
    },
}

impl Source {
    /// The framebuffer's own size, which rotation doesn't change.
    pub fn size(&self) -> Size {
        match self {
            Self::Surface { framebuffer, .. } => {
                let surface = &framebuffer.0;
                (surface.width() as u32, surface.height() as u32)
            }
            Self::Uploaded { size, .. } => *size,
        }
    }

    pub fn texture(&self) -> &ProtocolObject<dyn MTLTexture> {
        match self {
            Self::Surface { texture, .. } => texture,
            Self::Uploaded {
                textures, active, ..
            } => &textures[*active],
        }
    }

    pub fn seed(&self) -> u32 {
        match self {
            Self::Surface { framebuffer, .. } => framebuffer.seed(),
            Self::Uploaded { seed, .. } => *seed,
        }
    }

    /// Whether a pass started at `pass_seed` may have read a buffer that was
    /// overwritten while the GPU was reading it.
    pub fn torn(&self, pass_seed: u32) -> bool {
        match self {
            Self::Surface { framebuffer, .. } => framebuffer.seed() != pass_seed,
            // Ping-ponging keeps the previous texture untouched for one newer
            // upload; two or more uploads wrap back to the in-flight texture.
            Self::Uploaded { seed, .. } => seed.wrapping_sub(pass_seed) >= 2,
        }
    }
}

pub struct Gpu {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    commands: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    nv12: Pipeline,
    bgra: Pipeline,
}

impl Gpu {
    pub fn new() -> Result<Self, Missing> {
        let device = MTLCreateSystemDefaultDevice().ok_or(Missing::Gpu)?;
        let commands = device.newCommandQueue().ok_or(Missing::Gpu)?;
        let library = library(&device).map_err(shader_error)?;
        let pipeline = |name| {
            device
                .newComputePipelineStateWithFunction_error(&*function(&library, name)?)
                .map_err(shader_error)
        };
        Ok(Self {
            nv12: pipeline("nv12")?,
            bgra: pipeline("bgra")?,
            commands,
            device,
        })
    }

    pub fn source(&self, framebuffer: Framebuffer) -> Option<Source> {
        let texture = plane_texture(
            &self.device,
            &framebuffer.0,
            0,
            MTLPixelFormat::BGRA8Unorm,
            MTLTextureUsage::ShaderRead,
        )?;
        Some(Source::Surface {
            framebuffer,
            texture,
        })
    }

    /// Uploads `pixels` into an inactive ping-pong texture, reusing `existing`
    /// when its `(size, format)` match.
    pub fn upload(
        &self,
        existing: Option<Source>,
        pixels: &[u8],
        size: Size,
        stride: usize,
        format: PixelFormat,
    ) -> Option<Source> {
        let (textures, active, seed) = match existing {
            Some(Source::Uploaded {
                textures,
                active,
                size: prev_size,
                format: prev_format,
                seed,
            }) if prev_size == size && prev_format == format => {
                (textures, 1 - active, seed.wrapping_add(1))
            }
            _ => {
                let mtl_format = match format {
                    PixelFormat::Rgba8 => MTLPixelFormat::RGBA8Unorm,
                    PixelFormat::Bgra8 => MTLPixelFormat::BGRA8Unorm,
                };
                let t0 = upload_texture(&self.device, size, mtl_format)?;
                let t1 = upload_texture(&self.device, size, mtl_format)?;
                ([t0, t1], 0, 1)
            }
        };
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: size.0 as usize,
                height: size.1 as usize,
                depth: 1,
            },
        };
        // SAFETY: callers validate that `pixels` has at least `size.1 * stride`
        // bytes and `stride >= size.0 * 4`.
        unsafe {
            textures[active].replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                NonNull::new(pixels.as_ptr().cast_mut())?.cast(),
                stride,
            );
        }
        Some(Source::Uploaded {
            textures,
            active,
            size,
            format,
            seed,
        })
    }

    /// A surface for an upright picture of `size` screen pixels.
    pub fn canvas(&self, layout: Layout, size: Size) -> Option<Canvas> {
        canvas(&self.device, layout, size)
    }

    /// Draws the framebuffer into every canvas, which must be sized for the
    /// orientation, then calls `done` on a thread of Metal's with whether
    /// the GPU completed it. Returns false, and never calls
    /// it, if there is nothing to submit to.
    pub fn draw<'a>(
        &self,
        source: &Source,
        orientation: Orientation,
        canvases: impl IntoIterator<Item = &'a Canvas>,
        done: impl Fn(bool) + Send + 'static,
    ) -> bool {
        let Some(buffer) = self.commands.commandBuffer() else {
            return false;
        };
        let Some(encoder) = buffer.computeCommandEncoder() else {
            return false;
        };
        for canvas in canvases {
            let (width, height) = canvas.size;
            let (pipeline, luma_scale, threads) = match canvas.layout {
                Layout::Bgra => (&self.bgra, 1, (width, height)),
                // One to a chroma sample.
                Layout::Nv12 { luma_scale: 2 } => (&self.nv12, 2, (width, height)),
                Layout::Nv12 { luma_scale } => (
                    &self.nv12,
                    luma_scale,
                    (width.div_ceil(2), height.div_ceil(2)),
                ),
            };
            let params = Params {
                size: [width, height],
                orientation: orientation.raw(),
                luma_scale,
            };
            encoder.setComputePipelineState(pipeline);
            // SAFETY: the textures and the parameters the shader declares.
            unsafe {
                encoder.setTexture_atIndex(Some(source.texture()), 0);
                for (index, plane) in canvas.planes.iter().enumerate() {
                    encoder.setTexture_atIndex(Some(plane), index + 1);
                }
                encoder.setBytes_length_atIndex(
                    NonNull::from(&params).cast(),
                    size_of::<Params>(),
                    0,
                );
            }
            let grid = MTLSize {
                width: threads.0 as usize,
                height: threads.1 as usize,
                depth: 1,
            };
            let group = MTLSize {
                width: 16,
                height: 16,
                depth: 1,
            };
            encoder.dispatchThreads_threadsPerThreadgroup(grid, group);
        }
        encoder.endEncoding();
        let handler = RcBlock::new(
            move |buffer: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                // SAFETY: Metal passes the buffer it has finished with.
                let buffer = unsafe { buffer.as_ref() };
                done(buffer.status() == MTLCommandBufferStatus::Completed);
            },
        );
        // SAFETY: Metal copies the block.
        unsafe { buffer.addCompletedHandler(RcBlock::as_ptr(&handler)) };
        buffer.commit();
        true
    }
}

/// A pixel buffer of any content, over a surface that Metal can use.
pub fn pixel_buffer(width: usize, height: usize, format: u32) -> Option<CFRetained<CVPixelBuffer>> {
    let empty = CFDictionary::<CFString, CFType>::empty();
    let yes = CFBoolean::new(true);
    let mut buffer = std::ptr::null_mut();
    // SAFETY: a dictionary of CoreVideo's keys to the types they take, and a
    // valid out pointer; a success gives a reference.
    unsafe {
        let attributes = CFDictionary::<CFString, CFType>::from_slices(
            &[
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
            ],
            &[empty.as_ref(), yes.as_ref()],
        );
        CVPixelBufferCreate(
            None,
            width,
            height,
            format,
            Some(attributes.as_opaque()),
            NonNull::from(&mut buffer),
        );
        NonNull::new(buffer).map(|buffer| CFRetained::from_raw(buffer))
    }
}

/// A surface for an upright picture of `size` screen pixels.
pub fn canvas(
    device: &ProtocolObject<dyn MTLDevice>,
    layout: Layout,
    size: Size,
) -> Option<Canvas> {
    let (width, height) = (size.0 as usize, size.1 as usize);
    let (width, height, format, planes): (_, _, _, &[MTLPixelFormat]) = match layout {
        Layout::Nv12 { luma_scale } => (
            (width * luma_scale as usize).next_multiple_of(2),
            (height * luma_scale as usize).next_multiple_of(2),
            wire::NV12,
            &[MTLPixelFormat::R8Unorm, MTLPixelFormat::RG8Unorm],
        ),
        Layout::Bgra => (
            width,
            height,
            u32::from_be_bytes(*b"BGRA"),
            &[MTLPixelFormat::BGRA8Unorm],
        ),
    };
    // CoreVideo knows how planes have to be laid out. The buffer itself
    // counts as a use of the surface, so only the surface is kept.
    let surface = CVPixelBufferGetIOSurface(Some(&*pixel_buffer(width, height, format)?))?;
    let planes = planes
        .iter()
        .enumerate()
        .map(|(plane, format)| {
            plane_texture(
                device,
                &surface,
                plane,
                *format,
                MTLTextureUsage::ShaderWrite,
            )
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Canvas {
        surface,
        planes,
        layout,
        size,
    })
}

/// The luma and the chroma of an NV12 picture, to be read.
pub fn planes(
    device: &ProtocolObject<dyn MTLDevice>,
    picture: &CVPixelBuffer,
) -> Option<[Texture; 2]> {
    let surface = CVPixelBufferGetIOSurface(Some(picture))?;
    let plane =
        |plane, format| plane_texture(device, &surface, plane, format, MTLTextureUsage::ShaderRead);
    Some([
        plane(0, MTLPixelFormat::R8Unorm)?,
        plane(1, MTLPixelFormat::RG8Unorm)?,
    ])
}

fn upload_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    size: Size,
    format: MTLPixelFormat,
) -> Option<Texture> {
    let storage = if device.hasUnifiedMemory() {
        MTLStorageMode::Shared
    } else {
        MTLStorageMode::Managed
    };
    // SAFETY: `size` is validated non-zero; descriptor is configured for CPU
    // upload and compute shader read.
    unsafe {
        let descriptor =
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                size.0 as usize,
                size.1 as usize,
                false,
            );
        descriptor.setStorageMode(storage);
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        device.newTextureWithDescriptor(&descriptor)
    }
}

/// A plane of a surface as a texture, which counts as a use of the surface
/// while it lives.
fn plane_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    surface: &IOSurfaceRef,
    plane: usize,
    format: MTLPixelFormat,
    usage: MTLTextureUsage,
) -> Option<Texture> {
    // SAFETY: a plane of the surface, whose dimensions it takes.
    unsafe {
        let (width, height) = if surface.plane_count() == 0 {
            (surface.width(), surface.height())
        } else {
            (
                surface.width_of_plane(plane),
                surface.height_of_plane(plane),
            )
        };
        let descriptor =
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format, width, height, false,
            );
        descriptor.setUsage(usage);
        device.newTextureWithDescriptor_iosurface_plane(&descriptor, surface, plane)
    }
}

/// A function of convert.metal.
pub fn function(
    library: &ProtocolObject<dyn MTLLibrary>,
    name: &str,
) -> Result<Retained<ProtocolObject<dyn MTLFunction>>, Missing> {
    library
        .newFunctionWithName(&NSString::from_str(name))
        .ok_or_else(|| Missing::Shader(format!("it has no function {name}")))
}

pub fn shader_error(error: Retained<NSError>) -> Missing {
    Missing::Shader(error.localizedDescription().to_string())
}

#[cfg(chasm_metallib)]
pub fn library(
    device: &ProtocolObject<dyn MTLDevice>,
) -> Result<Retained<ProtocolObject<dyn MTLLibrary>>, Retained<NSError>> {
    static LIBRARY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/convert.metallib"));
    device.newLibraryWithData_error(&dispatch2::DispatchData::from_static_bytes(LIBRARY))
}

/// build.rs found no Metal compiler; macOS has one for source at run time.
#[cfg(not(chasm_metallib))]
pub fn library(
    device: &ProtocolObject<dyn MTLDevice>,
) -> Result<Retained<ProtocolObject<dyn MTLLibrary>>, Retained<NSError>> {
    let source = NSString::from_str(include_str!("convert.metal"));
    device.newLibraryWithSource_options_error(&source, None)
}
