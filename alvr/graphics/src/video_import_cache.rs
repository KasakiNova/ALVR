use alvr_common::parking_lot::Mutex;
use std::collections::HashMap;

type CacheKey = (u64, BufferKey);

const INVALIDATION_QUEUE_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BufferKey {
    Id(u64),
    Ptr(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Invalidation {
    Buffer(u64, BufferKey),
    Generation(u64),
    All,
}

impl Invalidation {
    fn apply<T>(self, entries: &mut HashMap<CacheKey, T>, mut remove: impl FnMut(T)) {
        match self {
            Self::Buffer(generation, key) => {
                if let Some(entry) = entries.remove(&(generation, key)) {
                    remove(entry);
                }
            }
            Self::Generation(generation) => {
                for (_, entry) in entries.extract_if(|(reader, _), _| *reader == generation) {
                    remove(entry);
                }
            }
            Self::All => entries.drain().for_each(|(_, entry)| remove(entry)),
        }
    }
}

#[derive(Default)]
pub struct VideoBufferInvalidations(Mutex<Vec<Invalidation>>);

impl VideoBufferInvalidations {
    pub fn invalidate_buffer(&self, generation: u64, key: BufferKey) {
        self.push(Invalidation::Buffer(generation, key));
    }

    pub fn purge_generation(&self, generation: u64) {
        self.push(Invalidation::Generation(generation));
    }

    fn push(&self, event: Invalidation) {
        let mut pending = self.0.lock();
        if pending.first() == Some(&Invalidation::All) {
            return;
        }
        if pending.len() == INVALIDATION_QUEUE_CAPACITY {
            pending.clear();
            pending.push(Invalidation::All);
        } else {
            pending.push(event);
        }
    }

    fn take(&self) -> Vec<Invalidation> {
        std::mem::take(&mut *self.0.lock())
    }
}

#[cfg(target_os = "android")]
mod android {
    use super::{BufferKey, CacheKey, VideoBufferInvalidations};
    use crate::{GL_TEXTURE_EXTERNAL_OES, GraphicsContext};
    use glow::{self as gl, HasContext};
    use std::{
        collections::HashMap,
        ffi::{c_char, c_void},
        ptr,
        sync::LazyLock,
    };

    #[link(name = "android")]
    unsafe extern "C" {
        fn AHardwareBuffer_acquire(buffer: *mut c_void);
        fn AHardwareBuffer_release(buffer: *mut c_void);
    }

    #[link(name = "dl")]
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    type GetBufferId = unsafe extern "C" fn(*const c_void, *mut u64) -> i32;

    static GET_BUFFER_ID: LazyLock<Option<GetBufferId>> = LazyLock::new(|| unsafe {
        // Android's RTLD_DEFAULT is NULL on LP64 and (void*) -1 on 32-bit.
        let handle = if cfg!(target_pointer_width = "64") {
            ptr::null_mut()
        } else {
            usize::MAX as *mut c_void
        };
        let symbol = dlsym(handle, c"AHardwareBuffer_getId".as_ptr());
        (!symbol.is_null()).then(|| std::mem::transmute::<*mut c_void, GetBufferId>(symbol))
    });

    pub fn ahb_get_id_available() -> bool {
        GET_BUFFER_ID.is_some()
    }

    /// # Safety
    /// `buffer` must be a live AHardwareBuffer.
    pub unsafe fn hardware_buffer_key(buffer: *mut c_void) -> BufferKey {
        let mut id = 0;
        if let Some(get_id) = *GET_BUFFER_ID
            && unsafe { get_id(buffer, &mut id) } == 0
        {
            BufferKey::Id(id)
        } else {
            BufferKey::Ptr(buffer as usize)
        }
    }

    struct Import {
        egl_image: khronos_egl::EGLImage,
        texture: gl::Texture,
        ahb_ptr: *mut c_void,
        last_used_frame: u64,
    }

    impl Import {
        fn destroy(self, context: &GraphicsContext) {
            unsafe {
                context.gl_context.delete_texture(self.texture);
                context.destroy_ahardwarebuffer_image(self.egl_image);
                AHardwareBuffer_release(self.ahb_ptr);
            }
        }
    }

    #[derive(Default)]
    pub struct VideoImportMetrics {
        pub hits: u64,
        pub misses: u64,
        pub evictions: u64,
        pub invalidations: u64,
        pub active_entries: usize,
    }

    #[derive(Default)]
    pub(crate) struct VideoImportCache {
        entries: HashMap<CacheKey, Import>,
        frame: u64,
        metrics: VideoImportMetrics,
    }

    impl VideoImportCache {
        pub(crate) fn begin_frame(
            &mut self,
            context: &GraphicsContext,
            invalidations: &VideoBufferInvalidations,
        ) {
            self.frame += 1;
            for event in invalidations.take() {
                event.apply(&mut self.entries, |entry| {
                    entry.destroy(context);
                    self.metrics.invalidations += 1;
                });
            }
        }

        pub(crate) unsafe fn texture(
            &mut self,
            context: &GraphicsContext,
            key: CacheKey,
            buffer: *mut c_void,
            capacity: usize,
        ) -> Option<gl::Texture> {
            if let Some(entry) = self.entries.get_mut(&key) {
                self.metrics.hits += 1;
                entry.last_used_frame = self.frame;
                return Some(entry.texture);
            }
            self.metrics.misses += 1;
            if self.entries.len() == capacity {
                // Keep every texture prepared for this frame alive through both eye draws.
                let (&oldest, _) = self.entries.iter()
                    .filter(|(_, entry)| entry.last_used_frame != self.frame)
                    .min_by_key(|(_, entry)| entry.last_used_frame)?;
                self.entries.remove(&oldest).unwrap().destroy(context);
                self.metrics.evictions += 1;
            }

            let gl = &context.gl_context;
            let texture = unsafe { gl.create_texture().ok()? };
            let Some(egl_image) = (unsafe { context.import_ahardwarebuffer(buffer, texture) }) else {
                unsafe { gl.delete_texture(texture) };
                return None;
            };
            unsafe {
                gl.tex_parameter_i32(GL_TEXTURE_EXTERNAL_OES, gl::TEXTURE_MIN_FILTER, gl::LINEAR as i32);
                gl.tex_parameter_i32(GL_TEXTURE_EXTERNAL_OES, gl::TEXTURE_MAG_FILTER, gl::LINEAR as i32);
                gl.tex_parameter_i32(GL_TEXTURE_EXTERNAL_OES, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as i32);
                gl.tex_parameter_i32(GL_TEXTURE_EXTERNAL_OES, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as i32);
                AHardwareBuffer_acquire(buffer);
            }
            self.entries.insert(key, Import {
                egl_image,
                texture,
                ahb_ptr: buffer,
                last_used_frame: self.frame,
            });
            Some(texture)
        }

        pub(crate) fn take_metrics(&mut self) -> VideoImportMetrics {
            let mut metrics = std::mem::take(&mut self.metrics);
            metrics.active_entries = self.entries.len();
            metrics
        }

        pub(crate) fn clear(&mut self, context: &GraphicsContext) {
            for (_, entry) in self.entries.drain() {
                entry.destroy(context);
            }
        }
    }
}

#[cfg(target_os = "android")]
pub use android::{VideoImportMetrics, ahb_get_id_available, hardware_buffer_key};
#[cfg(target_os = "android")]
pub(crate) use android::VideoImportCache;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidating_a_reader_does_not_evict_reused_buffer_ids_from_its_successor() {
        let key = BufferKey::Ptr(42);
        let mut entries = HashMap::from([((7, key), "old import"), ((8, key), "replacement import")]);
        let queue = VideoBufferInvalidations::default();
        queue.purge_generation(7);
        queue.invalidate_buffer(7, key);
        let mut destroyed = Vec::new();
        for event in queue.take() {
            event.apply(&mut entries, |entry| destroyed.push(entry));
        }
        assert_eq!(destroyed, ["old import"]);
        assert_eq!(entries.get(&(8, key)), Some(&"replacement import"));
    }

    #[test]
    fn invalidations_do_not_drop_generations_when_queue_fills() {
        let queue = VideoBufferInvalidations::default();
        queue.invalidate_buffer(7, BufferKey::Id(42));
        queue.purge_generation(8);
        assert_eq!(
            queue.take(),
            [Invalidation::Buffer(7, BufferKey::Id(42)), Invalidation::Generation(8)]
        );
        for generation in 0..=INVALIDATION_QUEUE_CAPACITY as u64 {
            queue.invalidate_buffer(generation, BufferKey::Ptr(42));
        }
        queue.purge_generation(100);
        assert_eq!(queue.take(), [Invalidation::All]);
        queue.purge_generation(101);
        assert_eq!(queue.take(), [Invalidation::Generation(101)]);
    }
}
