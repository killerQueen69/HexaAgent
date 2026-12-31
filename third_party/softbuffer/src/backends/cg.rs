use crate::backend_interface::*;
use crate::error::InitError;
use crate::{Rect, SoftBufferError};
use core_graphics::base::{
    kCGBitmapByteOrder32Little, kCGImageAlphaNoneSkipFirst, kCGRenderingIntentDefault,
};
use core_graphics::color_space::CGColorSpace;
use core_graphics::data_provider::CGDataProvider;
use core_graphics::image::CGImage;
use foreign_types::ForeignType;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2::{declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{
    ns_string, CGPoint, MainThreadMarker, NSDictionary, NSKeyValueChangeKey,
    NSKeyValueChangeNewKey, NSKeyValueObservingOptions, NSNumber, NSObject,
    NSObjectNSKeyValueObserverRegistration, NSString, NSValue,
};
use objc2_quartz_core::{kCAGravityTopLeft, CALayer, CATransaction};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};

use std::ffi::c_void;
use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::ptr;
use std::sync::Arc;

#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    static kIOSurfaceWidth: *const c_void;
    static kIOSurfaceHeight: *const c_void;
    static kIOSurfaceBytesPerElement: *const c_void;
    static kIOSurfacePixelFormat: *const c_void;
    fn IOSurfaceCreate(properties: *const c_void) -> *mut c_void;
    fn IOSurfaceLock(buffer: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(buffer: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddress(buffer: *mut c_void) -> *mut c_void;
    fn IOSurfaceGetBytesPerRow(buffer: *mut c_void) -> usize;
    fn IOSurfaceIsInUse(buffer: *mut c_void) -> u8;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFNumberCreate(allocator: *const c_void, the_type: isize, value_ptr: *const c_void) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

/// Allocate an empty BGRA `IOSurface` of `width × height`.
fn alloc_iosurface(width: usize, height: usize) -> Option<*mut c_void> {
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
    let w = i32::try_from(width).ok()?;
    let h = i32::try_from(height).ok()?;
    let bpe: i32 = 4;
    let fmt: i32 = u32::from_be_bytes(*b"BGRA") as i32;
    if w <= 0 || h <= 0 {
        return None;
    }
    // SAFETY: CoreFoundation and IOSurface calls with valid stack pointers and balanced CFRelease.
    unsafe {
        let vals = [
            CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&w as *const i32).cast()),
            CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&h as *const i32).cast()),
            CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&bpe as *const i32).cast()),
            CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&fmt as *const i32).cast()),
        ];
        if vals.iter().any(|v| v.is_null()) {
            for v in vals {
                if !v.is_null() {
                    CFRelease(v);
                }
            }
            return None;
        }
        let keys = [
            kIOSurfaceWidth,
            kIOSurfaceHeight,
            kIOSurfaceBytesPerElement,
            kIOSurfacePixelFormat,
        ];
        let dict = CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            keys.len() as isize,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        for v in vals {
            CFRelease(v);
        }
        if dict.is_null() {
            return None;
        }
        let surface = IOSurfaceCreate(dict);
        CFRelease(dict);
        (!surface.is_null()).then_some(surface)
    }
}

/// Present pixels via an `IOSurface` so `CALayer` hands the buffer straight to
/// WindowServer without `CA::Render::create_image_by_rendering` allocating
/// multi-megabyte `Malloc Large` copies on every resize.
fn create_iosurface(width: usize, height: usize, pixels: &[u32]) -> Option<*mut c_void> {
    if pixels.len() < width.checked_mul(height)? {
        return None;
    }
    let surface = alloc_iosurface(width, height)?;
    // SAFETY: `surface` is a newly created `IOSurfaceRef`; locked/unlocked around row copies.
    unsafe {
        if IOSurfaceLock(surface, 0, ptr::null_mut()) != 0 {
            CFRelease(surface);
            return None;
        }
        let base = IOSurfaceGetBaseAddress(surface).cast::<u8>();
        let stride = IOSurfaceGetBytesPerRow(surface);
        if !base.is_null() && stride >= width * 4 {
            for y in 0..height {
                let dst = std::slice::from_raw_parts_mut(base.add(y * stride).cast::<u32>(), width);
                let src = &pixels[y * width..(y + 1) * width];
                for (d, &s) in dst.iter_mut().zip(src) {
                    *d = s | 0xFF00_0000;
                }
            }
        }
        IOSurfaceUnlock(surface, 0, ptr::null_mut());
        Some(surface)
    }
}

/// Anonymous mmap so each frame's pixels go back to the OS when Core Graphics
/// releases the image, instead of lingering in malloc's large-block cache.
struct Buffer {
    ptr: *mut u32,
    len: usize,
}

// SAFETY: `Buffer` uniquely owns its mapping.
unsafe impl Send for Buffer {}
unsafe impl Sync for Buffer {}

impl Buffer {
    fn new(len: usize) -> Self {
        // SAFETY: anonymous private mapping, zero-filled; failure checked below.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len.max(1) * 4,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert!(ptr != libc::MAP_FAILED, "softbuffer mmap failed");
        Self { ptr: ptr.cast(), len }
    }
}

impl Deref for Buffer {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        // SAFETY: the mapping holds `len` initialised u32s.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl std::ops::DerefMut for Buffer {
    fn deref_mut(&mut self) -> &mut [u32] {
        // SAFETY: as above; `&mut self` is exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the region mapped in `new`.
        unsafe { libc::munmap(self.ptr.cast(), self.len.max(1) * 4) };
    }
}

impl AsRef<[u8]> for Buffer {
    fn as_ref(&self) -> &[u8] {
        bytemuck::cast_slice(self)
    }
}

declare_class!(
    struct Observer;

    unsafe impl ClassType for Observer {
        type Super = NSObject;
        type Mutability = mutability::InteriorMutable;
        const NAME: &'static str = "SoftbufferObserver";
    }

    impl DeclaredClass for Observer {
        type Ivars = Retained<CALayer>;
    }

    // NSKeyValueObserving
    unsafe impl Observer {
        #[method(observeValueForKeyPath:ofObject:change:context:)]
        fn observe_value(
            &self,
            key_path: Option<&NSString>,
            _object: Option<&AnyObject>,
            change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
            _context: *mut c_void,
        ) {
            self.update(key_path, change);
        }
    }
);

// SAFETY: The `CALayer` that the observer contains is thread safe.
unsafe impl Send for Observer {}
unsafe impl Sync for Observer {}

impl Observer {
    fn new(layer: &CALayer) -> Retained<Self> {
        let this = Self::alloc().set_ivars(layer.retain());
        unsafe { msg_send_id![super(this), init] }
    }

    fn update(
        &self,
        key_path: Option<&NSString>,
        change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
    ) {
        let layer = self.ivars();

        let change =
            change.expect("requested a change dictionary in `addObserver`, but none was provided");
        let new = change
            .get(unsafe { NSKeyValueChangeNewKey })
            .expect("requested change dictionary did not contain `NSKeyValueChangeNewKey`");

        // NOTE: Setting these values usually causes a quarter second animation to occur, which is
        // undesirable.
        //
        // However, since we're setting them inside an observer, there already is a transaction
        // ongoing, and as such we don't need to wrap this in a `CATransaction` ourselves.

        if key_path == Some(ns_string!("contentsScale")) {
            let new = unsafe { &*(new as *const AnyObject as *const NSNumber) };
            let scale_factor = new.as_cgfloat();

            // Set the scale factor of the layer to match the root layer when it changes (e.g. if
            // moved to a different monitor, or monitor settings changed).
            layer.setContentsScale(scale_factor);
        } else if key_path == Some(ns_string!("bounds")) {
            let new = unsafe { &*(new as *const AnyObject as *const NSValue) };
            let bounds = new.get_rect().expect("new bounds value was not CGRect");

            // Set `bounds` and `position` so that the new layer is inside the superlayer.
            //
            // This differs from just setting the `bounds`, as it also takes into account any
            // translation that the superlayer may have that we'd want to preserve.
            layer.setFrame(bounds);
        } else {
            panic!("unknown observed keypath {key_path:?}");
        }
    }
}

pub struct CGImpl<D, W> {
    /// Our layer.
    layer: SendCALayer,
    /// The layer that our layer was created from.
    ///
    /// Can also be retrieved from `layer.superlayer()`.
    root_layer: SendCALayer,
    observer: Retained<Observer>,
    color_space: SendCGColorSpace,
    /// The width of the underlying buffer.
    width: usize,
    /// The height of the underlying buffer.
    height: usize,
    /// Reusable double-buffered IOSurface pool matching `(width, height)`.
    /// Eliminates per-frame staging mmap + full-frame memcpy and caps in-flight surfaces to 2.
    surface_pool: Vec<SendIoSurface>,
    window_handle: W,
    _display: PhantomData<D>,
}

impl<D, W> CGImpl<D, W> {
    fn clear_surface_pool(&mut self) {
        for SendIoSurface(surf) in self.surface_pool.drain(..) {
            // SAFETY: Balanced release for `alloc_iosurface`.
            unsafe { CFRelease(surf) };
        }
    }

    fn acquire_direct_iosurface(&mut self) -> Option<(*mut c_void, *mut u32, usize)> {
        let len = self.width.checked_mul(self.height)?;
        if len == 0 {
            return None;
        }
        let expected_stride = self.width.checked_mul(4)?;
        let mut chosen = None;
        for &SendIoSurface(surf) in &self.surface_pool {
            // SAFETY: `surf` is an owned `IOSurfaceRef` in `self.surface_pool`.
            if unsafe { IOSurfaceIsInUse(surf) } == 0 {
                chosen = Some(surf);
                break;
            }
        }
        let surface = match chosen {
            Some(s) => s,
            None if self.surface_pool.len() < 2 => {
                let s = alloc_iosurface(self.width, self.height)?;
                // Verify stride is exact before keeping in direct-write pool.
                // SAFETY: `s` is a valid `IOSurfaceRef`.
                if unsafe { IOSurfaceGetBytesPerRow(s) } != expected_stride {
                    // SAFETY: Balanced release.
                    unsafe { CFRelease(s) };
                    return None;
                }
                self.surface_pool.push(SendIoSurface(s));
                s
            }
            None => self.surface_pool[0].0,
        };
        // SAFETY: `surface` is live and stride == width * 4 was verified.
        unsafe {
            if IOSurfaceLock(surface, 0, ptr::null_mut()) != 0 {
                return None;
            }
            let base = IOSurfaceGetBaseAddress(surface).cast::<u32>();
            if base.is_null() {
                IOSurfaceUnlock(surface, 0, ptr::null_mut());
                return None;
            }
            Some((surface, base, len))
        }
    }
}

impl<D, W> Drop for CGImpl<D, W> {
    fn drop(&mut self) {
        // SAFETY: Registered in `new`, must be removed before the observer is deallocated.
        unsafe {
            self.root_layer
                .removeObserver_forKeyPath(&self.observer, ns_string!("contentsScale"));
            self.root_layer
                .removeObserver_forKeyPath(&self.observer, ns_string!("bounds"));
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        // SAFETY: `None` clears the layer's contents so Core Graphics can drop the IOSurface immediately.
        unsafe { self.layer.setContents(None) };
        CATransaction::commit();
        self.clear_surface_pool();
        self.layer.removeFromSuperlayer();
    }
}

impl<D: HasDisplayHandle, W: HasWindowHandle> SurfaceInterface<D, W> for CGImpl<D, W> {
    type Context = D;
    type Buffer<'a> = BufferImpl<'a, D, W> where Self: 'a;

    fn new(window_src: W, _display: &D) -> Result<Self, InitError<W>> {
        // `NSView`/`UIView` can only be accessed from the main thread.
        let _mtm = MainThreadMarker::new().ok_or(SoftBufferError::PlatformError(
            Some("can only access Core Graphics handles from the main thread".to_string()),
            None,
        ))?;

        let root_layer = match window_src.window_handle()?.as_raw() {
            RawWindowHandle::AppKit(handle) => {
                // SAFETY: The pointer came from `WindowHandle`, which ensures that the
                // `AppKitWindowHandle` contains a valid pointer to an `NSView`.
                //
                // We use `NSObject` here to avoid importing `objc2-app-kit`.
                let view: &NSObject = unsafe { handle.ns_view.cast().as_ref() };

                // Force the view to become layer backed
                let _: () = unsafe { msg_send![view, setWantsLayer: Bool::YES] };

                // SAFETY: `-[NSView layer]` returns an optional `CALayer`
                let layer: Option<Retained<CALayer>> = unsafe { msg_send_id![view, layer] };
                layer.expect("failed making the view layer-backed")
            }
            RawWindowHandle::UiKit(handle) => {
                // SAFETY: The pointer came from `WindowHandle`, which ensures that the
                // `UiKitWindowHandle` contains a valid pointer to an `UIView`.
                //
                // We use `NSObject` here to avoid importing `objc2-ui-kit`.
                let view: &NSObject = unsafe { handle.ui_view.cast().as_ref() };

                // SAFETY: `-[UIView layer]` returns `CALayer`
                let layer: Retained<CALayer> = unsafe { msg_send_id![view, layer] };
                layer
            }
            _ => return Err(InitError::Unsupported(window_src)),
        };

        // Add a sublayer, to avoid interfering with the root layer, since setting the contents of
        // e.g. a view-controlled layer is brittle.
        let layer = CALayer::new();
        root_layer.addSublayer(&layer);

        // Set the anchor point and geometry. Softbuffer's uses a coordinate system with the origin
        // in the top-left corner.
        //
        // NOTE: This doesn't really matter unless we start modifying the `position` of our layer
        // ourselves, but it's nice to have in place.
        layer.setAnchorPoint(CGPoint::new(0.0, 0.0));
        layer.setGeometryFlipped(true);

        // Do not use auto-resizing mask.
        //
        // This is done to work around a bug in macOS 14 and above, where views using auto layout
        // may end up setting fractional values as the bounds, and that in turn doesn't propagate
        // properly through the auto-resizing mask and with contents gravity.
        //
        // Instead, we keep the bounds of the layer in sync with the root layer using an observer,
        // see below.
        //
        // layer.setAutoresizingMask(kCALayerHeightSizable | kCALayerWidthSizable);

        let observer = Observer::new(&layer);
        // Observe changes to the root layer's bounds and scale factor, and apply them to our layer.
        //
        // The previous implementation updated the scale factor inside `resize`, but this works
        // poorly with transactions, and is generally inefficient. Instead, we update the scale
        // factor only when needed because the super layer's scale factor changed.
        //
        // Note that inherent in this is an explicit design decision: We control the `bounds` and
        // `contentsScale` of the layer directly, and instead let the `resize` call that the user
        // controls only be the size of the underlying buffer.
        //
        // SAFETY: Observer deregistered in `Drop` before the observer object is deallocated.
        unsafe {
            root_layer.addObserver_forKeyPath_options_context(
                &observer,
                ns_string!("contentsScale"),
                NSKeyValueObservingOptions::NSKeyValueObservingOptionNew
                    | NSKeyValueObservingOptions::NSKeyValueObservingOptionInitial,
                ptr::null_mut(),
            );
            root_layer.addObserver_forKeyPath_options_context(
                &observer,
                ns_string!("bounds"),
                NSKeyValueObservingOptions::NSKeyValueObservingOptionNew
                    | NSKeyValueObservingOptions::NSKeyValueObservingOptionInitial,
                ptr::null_mut(),
            );
        }

        // Set the content so that it is placed in the top-left corner if it does not have the same
        // size as the surface itself.
        //
        // TODO(madsmtm): Consider changing this to `kCAGravityResize` to stretch the content if
        // resized to something that doesn't fit, see #177.
        layer.setContentsGravity(unsafe { kCAGravityTopLeft });

        // Initialize color space here, to reduce work later on.
        let color_space = CGColorSpace::create_device_rgb();

        // Grab initial width and height from the layer (whose properties have just been initialized
        // by the observer using `NSKeyValueObservingOptionInitial`).
        let size = layer.bounds().size;
        let scale_factor = layer.contentsScale();
        let width = (size.width * scale_factor) as usize;
        let height = (size.height * scale_factor) as usize;

        Ok(Self {
            layer: SendCALayer(layer),
            root_layer: SendCALayer(root_layer),
            observer,
            color_space: SendCGColorSpace(color_space),
            width,
            height,
            surface_pool: Vec::with_capacity(2),
            _display: PhantomData,
            window_handle: window_src,
        })
    }

    #[inline]
    fn window(&self) -> &W {
        &self.window_handle
    }

    fn resize(&mut self, width: NonZeroU32, height: NonZeroU32) -> Result<(), SoftBufferError> {
        let next_w = width.get() as usize;
        let next_h = height.get() as usize;
        if self.width != next_w || self.height != next_h {
            self.clear_surface_pool();
            self.width = next_w;
            self.height = next_h;
        }
        Ok(())
    }

    fn buffer_mut(&mut self) -> Result<BufferImpl<'_, D, W>, SoftBufferError> {
        if let Some((surface, ptr, len)) = self.acquire_direct_iosurface() {
            return Ok(BufferImpl {
                storage: Some(BufferStorage::DirectIoSurface { surface, ptr, len }),
                imp: self,
            });
        }
        Ok(BufferImpl {
            storage: Some(BufferStorage::Staging(Buffer::new(self.width * self.height))),
            imp: self,
        })
    }
}

struct SendIoSurface(*mut c_void);
// SAFETY: `IOSurfaceRef` is a kernel-backed CoreFoundation object safe to send across threads.
unsafe impl Send for SendIoSurface {}

enum BufferStorage {
    DirectIoSurface {
        surface: *mut c_void,
        ptr: *mut u32,
        len: usize,
    },
    Staging(Buffer),
}

// SAFETY: `BufferStorage` uniquely holds either an exclusively locked `IOSurface` or an owned `Buffer`.
unsafe impl Send for BufferStorage {}

pub struct BufferImpl<'a, D, W> {
    imp: &'a mut CGImpl<D, W>,
    storage: Option<BufferStorage>,
}

impl<'a, D, W> Drop for BufferImpl<'a, D, W> {
    fn drop(&mut self) {
        if let Some(BufferStorage::DirectIoSurface { surface, .. }) = self.storage.take() {
            // SAFETY: Balanced unlock if `BufferImpl` was dropped without `present()`.
            unsafe { IOSurfaceUnlock(surface, 0, ptr::null_mut()) };
        }
    }
}

impl<'a, D: HasDisplayHandle, W: HasWindowHandle> BufferInterface for BufferImpl<'a, D, W> {
    #[inline]
    fn pixels(&self) -> &[u32] {
        match self.storage.as_ref().expect("buffer storage present") {
            BufferStorage::DirectIoSurface { ptr, len, .. } => {
                // SAFETY: Locked `IOSurface` base pointer valid for `len` u32 pixels.
                unsafe { std::slice::from_raw_parts(*ptr, *len) }
            }
            BufferStorage::Staging(buf) => buf,
        }
    }

    #[inline]
    fn pixels_mut(&mut self) -> &mut [u32] {
        match self.storage.as_mut().expect("buffer storage present") {
            BufferStorage::DirectIoSurface { ptr, len, .. } => {
                // SAFETY: Exclusively locked `IOSurface` base pointer valid for `len` u32 pixels.
                unsafe { std::slice::from_raw_parts_mut(*ptr, *len) }
            }
            BufferStorage::Staging(buf) => buf,
        }
    }

    fn age(&self) -> u8 {
        0
    }

    fn present(mut self) -> Result<(), SoftBufferError> {
        let Some(storage) = self.storage.take() else {
            return Ok(());
        };
        let buffer = match storage {
            BufferStorage::DirectIoSurface { surface, ptr, len } => {
                // Ensure opaque alpha in-place before handing to CALayer.
                // SAFETY: Exclusively locked `IOSurface` base pointer valid for `len` u32 pixels.
                let slice = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
                for px in slice.iter_mut() {
                    *px |= 0xFF00_0000;
                }
                // SAFETY: Matches `IOSurfaceLock` acquired in `acquire_direct_iosurface`.
                unsafe { IOSurfaceUnlock(surface, 0, ptr::null_mut()) };

                CATransaction::begin();
                CATransaction::setDisableActions(true);
                // SAFETY: `IOSurfaceRef` is a valid `CALayer.contents` object; CALayer retains it.
                unsafe {
                    let contents = (surface as *mut AnyObject).as_ref();
                    self.imp.layer.setContents(contents);
                }
                CATransaction::commit();
                return Ok(());
            }
            BufferStorage::Staging(buf) => buf,
        };
        if let Some(surface) = create_iosurface(self.imp.width, self.imp.height, &buffer) {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            // SAFETY: `IOSurfaceRef` is a valid `CALayer.contents` object; CALayer retains it.
            unsafe {
                let contents = (surface as *mut AnyObject).as_ref();
                self.imp.layer.setContents(contents);
            }
            CATransaction::commit();
            // SAFETY: balanced release of `IOSurfaceCreate`.
            unsafe { CFRelease(surface) };
            return Ok(());
        }
        let data_provider = CGDataProvider::from_buffer(Arc::new(buffer));

        let image = CGImage::new(
            self.imp.width,
            self.imp.height,
            8,
            32,
            self.imp.width * 4,
            &self.imp.color_space.0,
            kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst,
            &data_provider,
            false,
            kCGRenderingIntentDefault,
        );
        let contents = unsafe { (image.as_ptr() as *mut AnyObject).as_ref() };

        // The CALayer has a default action associated with a change in the layer contents, causing
        // a quarter second fade transition to happen every time a new buffer is applied. This can
        // be avoided by wrapping the operation in a transaction and disabling all actions.
        CATransaction::begin();
        CATransaction::setDisableActions(true);

        // SAFETY: The contents is `CGImage`, which is a valid class for `contents`.
        unsafe { self.imp.layer.setContents(contents) };

        CATransaction::commit();
        Ok(())
    }

    fn present_with_damage(self, _damage: &[Rect]) -> Result<(), SoftBufferError> {
        self.present()
    }
}

struct SendCGColorSpace(CGColorSpace);
// SAFETY: `CGColorSpace` is immutable, and can freely be shared between threads.
unsafe impl Send for SendCGColorSpace {}
unsafe impl Sync for SendCGColorSpace {}

struct SendCALayer(Retained<CALayer>);
// CALayer is thread safe, like most things in Core Animation, see:
// https://developer.apple.com/documentation/quartzcore/catransaction/1448267-lock?language=objc
// https://stackoverflow.com/questions/76250226/how-to-render-content-of-calayer-on-a-background-thread
unsafe impl Send for SendCALayer {}
unsafe impl Sync for SendCALayer {}

impl Deref for SendCALayer {
    type Target = CALayer;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
