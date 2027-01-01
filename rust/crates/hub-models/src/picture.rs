//! The pixels of an image, with the library and the steps of the versions before: another way of
//! reading it gives other vectors.

#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::path::Path;
use std::ptr::{null, null_mut};

use libloading::Library;

use crate::Failure;
use crate::library::{VIPS, told};

const MOST_PIXELS: u64 = 40_000_000;
const MOST_BANDS: c_int = 5;
const MOST_DRAWN: c_int = 32_767;

const SEQUENTIAL: c_int = 1;
const FAIL_ON_WARNING: c_int = 3;
const UCHAR: c_int = 0;
const USHORT: c_int = 2;
const CMYK: c_int = 15;
const LABS: c_int = 21;
const SRGB: c_int = 22;
const RGB16: c_int = 25;
const GREY16: c_int = 26;
const D0: c_int = 0;
const D90: c_int = 1;
const D180: c_int = 2;
const D270: c_int = 3;
const HORIZONTAL: c_int = 0;
const PERCEPTUAL: c_int = 0;

const END: *const c_char = null();

type Raw = *mut c_void;
type Step = unsafe extern "C" fn(Raw, *mut Raw, ...) -> c_int;
type StepOf = unsafe extern "C" fn(Raw, *mut Raw, c_int, ...) -> c_int;
type Scaled = unsafe extern "C" fn(Raw, *mut Raw, f64, ...) -> c_int;
type Property = unsafe extern "C" fn(Raw) -> c_int;

macro_rules! functions {
    ($($name:ident: $kind:ty,)+) => {
        struct Functions {
            $($name: $kind,)+
        }

        impl Functions {
            fn find(library: &'static Library) -> Result<Self, libloading::Error> {
                // SAFETY: the types are the ones of the headers of libvips 8.18, and the library
                // is never unloaded.
                unsafe {
                    Ok(Self {
                        $($name: *library.get(stringify!($name))?,)+
                    })
                }
            }
        }
    };
}

functions! {
    g_free: unsafe extern "C" fn(*mut c_void),
    g_object_unref: unsafe extern "C" fn(Raw),
    vips_affine: unsafe extern "C" fn(Raw, *mut Raw, f64, f64, f64, f64, ...) -> c_int,
    vips_cache_set_max: unsafe extern "C" fn(c_int),
    vips_cast: StepOf,
    vips_colourspace: StepOf,
    vips_concurrency_set: unsafe extern "C" fn(c_int),
    vips_error_buffer: unsafe extern "C" fn() -> *const c_char,
    vips_error_clear: unsafe extern "C" fn(),
    vips_extract_band: StepOf,
    vips_flip: StepOf,
    vips_foreign_find_load_buffer: unsafe extern "C" fn(*const u8, usize) -> *const c_char,
    vips_icc_transform: unsafe extern "C" fn(Raw, *mut Raw, *const c_char, ...) -> c_int,
    vips_image_copy_memory: unsafe extern "C" fn(Raw) -> Raw,
    vips_image_get_bands: Property,
    vips_image_get_format: Property,
    vips_image_get_height: Property,
    vips_image_get_int: unsafe extern "C" fn(Raw, *const c_char, *mut c_int) -> c_int,
    vips_image_get_interpretation: Property,
    vips_image_get_typeof: unsafe extern "C" fn(Raw, *const c_char) -> usize,
    vips_image_get_width: Property,
    vips_image_get_yres: unsafe extern "C" fn(Raw) -> f64,
    vips_image_hasalpha: Property,
    vips_image_new_from_buffer: unsafe extern "C" fn(*const u8, usize, *const c_char, ...) -> Raw,
    vips_image_new_from_memory_copy:
        unsafe extern "C" fn(*const u8, usize, c_int, c_int, c_int, c_int) -> Raw,
    vips_image_write_to_memory: unsafe extern "C" fn(Raw, *mut usize) -> *mut u8,
    vips_init: unsafe extern "C" fn(*const c_char) -> c_int,
    vips_interpolate_new: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    vips_premultiply: Step,
    vips_resize: Scaled,
    vips_rot: StepOf,
    vips_unpremultiply: Step,
}

/// Pixels of 8 bits, one band next to the other.
pub struct Pixels {
    pub width: usize,
    pub height: usize,
    /// Three, or four with the transparency.
    pub bands: usize,
    /// Rows in a millimetre.
    pub density: f64,
    pub data: Vec<u8>,
}

/// How a file is opened, besides whole.
#[derive(Clone, Copy)]
enum Opened {
    Whole,
    /// One of its images.
    Page(c_int),
    /// Already smaller, that many times.
    Shrunk(c_int),
    Scaled(f64),
}

/// The library of the images.
pub struct Pictures(Functions);

struct Picture<'a> {
    library: &'a Pictures,
    raw: Raw,
}

impl Drop for Picture<'_> {
    fn drop(&mut self) {
        // SAFETY: it holds one reference to an object of the library.
        unsafe { (self.library.0.g_object_unref)(self.raw) }
    }
}

impl Pictures {
    pub fn load(libraries: &Path) -> Result<Self, Failure> {
        let missing = |error: libloading::Error| {
            format!("El procesamiento de imágenes no está disponible en este equipo: {error}")
        };
        // SAFETY: it is the library that came with the hub, and what it runs when it loads is GLib.
        let library = unsafe { Library::new(libraries.join(VIPS)) }.map_err(missing)?;
        let functions = Functions::find(Box::leak(Box::new(library))).map_err(missing)?;
        let pictures = Self(functions);
        // SAFETY: once, before anything else, and with a name that never ends.
        pictures.done(unsafe { (pictures.0.vips_init)(c"agenthub".as_ptr()) })?;
        // SAFETY: the library is ready. What it kept would refer to files that are gone.
        unsafe {
            (pictures.0.vips_cache_set_max)(0);
            (pictures.0.vips_concurrency_set)(1);
        }
        Ok(pictures)
    }

    fn failed(&self) -> Failure {
        // SAFETY: the library always has a text there, and it is copied before it is cleared.
        unsafe {
            let why = CStr::from_ptr((self.0.vips_error_buffer)());
            let why = why.to_string_lossy().trim_end().to_owned();
            (self.0.vips_error_clear)();
            why
        }
    }

    fn done(&self, code: c_int) -> Result<(), Failure> {
        (code == 0).then_some(()).ok_or_else(|| self.failed())
    }

    /// What a step says is also there when it goes on without what it lacks.
    fn forget(&self) {
        // SAFETY: the library is ready.
        unsafe { (self.0.vips_error_clear)() }
    }

    fn held(&self, raw: Raw) -> Result<Picture<'_>, Failure> {
        match raw.is_null() {
            true => Err(self.failed()),
            false => Ok(Picture { library: self, raw }),
        }
    }

    /// `data` has to live as long as what is made of it.
    fn open(&self, data: &[u8], opened: Opened) -> Result<Picture<'_>, Failure> {
        let new = self.0.vips_image_new_from_buffer;
        let (from, length, plain) = (data.as_ptr(), data.len(), c"".as_ptr());
        let (access, fail) = (c"access".as_ptr(), c"fail_on".as_ptr());
        // SAFETY: each option goes with a value of its type, and the list ends with a null.
        let raw = unsafe {
            match opened {
                Opened::Whole => new(
                    from,
                    length,
                    plain,
                    access,
                    SEQUENTIAL,
                    fail,
                    FAIL_ON_WARNING,
                    END,
                ),
                Opened::Page(page) => new(
                    from,
                    length,
                    plain,
                    access,
                    SEQUENTIAL,
                    fail,
                    FAIL_ON_WARNING,
                    c"page".as_ptr(),
                    page,
                    END,
                ),
                Opened::Shrunk(times) => new(
                    from,
                    length,
                    plain,
                    access,
                    SEQUENTIAL,
                    fail,
                    FAIL_ON_WARNING,
                    c"shrink".as_ptr(),
                    times,
                    END,
                ),
                Opened::Scaled(scale) => new(
                    from,
                    length,
                    plain,
                    access,
                    SEQUENTIAL,
                    fail,
                    FAIL_ON_WARNING,
                    c"scale".as_ptr(),
                    scale,
                    END,
                ),
            }
        };
        self.held(raw)
    }

    /// The image upright, in sRGB and without its transparency.
    pub fn read(&self, data: &[u8]) -> Result<Pixels, Failure> {
        self.prepared(data, None)
    }

    /// The same, but it keeps its transparency and no side is longer than `side`.
    pub fn within(&self, data: &[u8], side: f64) -> Result<Pixels, Failure> {
        self.prepared(data, Some(side))
    }

    fn prepared(&self, data: &[u8], side: Option<f64>) -> Result<Pixels, Failure> {
        self.forget();
        // SAFETY: the bytes are there for as long as the call. The name it gives is a constant.
        let kind = unsafe {
            let name = (self.0.vips_foreign_find_load_buffer)(data.as_ptr(), data.len());
            (!name.is_null()).then(|| CStr::from_ptr(name).to_bytes())
        };
        let kind = kind.ok_or("Input buffer contains unsupported image format")?;
        let is = |name: &str| kind.starts_with(format!("VipsForeignLoad{name}").as_bytes());
        let corrupt = |why| format!("Input buffer has corrupt header: {why}");
        let mut picture = self.open(data, Opened::Whole).map_err(corrupt)?;
        if is("Heif") && picture.number(c"n-pages").is_some_and(|pages| pages > 1) {
            // The one its author chose is not always the first.
            if let Some(page) = picture.number(c"heif-primary").filter(|page| *page != 0) {
                picture = self.open(data, Opened::Page(page)).map_err(corrupt)?;
            }
        }
        let (width, height) = picture.sides();
        if u64::from(width.unsigned_abs()) * u64::from(height.unsigned_abs()) > MOST_PIXELS {
            return Err("Input image exceeds pixel limit".to_owned());
        }
        if picture.bands() > MOST_BANDS {
            return Err("Input image exceeds channel limit".to_owned());
        }
        let (angle, mirrored) = match picture.number(c"orientation") {
            Some(2) => (D0, true),
            Some(3) => (D180, false),
            Some(4) => (D180, true),
            Some(5) => (D90, true),
            Some(6) => (D90, false),
            Some(7) => (D270, true),
            Some(8) => (D270, false),
            _ => (D0, false),
        };
        if let Some(side) = side {
            let times = picture.times(side);
            let opened = if is("Jpeg") || is("Uhdr") {
                Some(shrink(times))
                    .filter(|times| *times > 1)
                    .map(Opened::Shrunk)
            } else {
                let scales = is("Webp") && times > 1.0 || is("Svg") && times != 1.0;
                scales.then_some(Opened::Scaled(1.0 / times))
            };
            if let Some(opened) = opened {
                picture = self.open(data, opened)?;
            }
        }
        let (width, height) = picture.sides();
        if is("Svg") && width.max(height) > MOST_DRAWN {
            return Err("Input SVG image exceeds 32767x32767 pixel limit".to_owned());
        }
        picture = picture.in_device_space()?;
        if let Some(side) = side {
            picture = picture.reduced(picture.shrinks(side))?;
        }
        if angle != D0 {
            // SAFETY: a picture of the library. Turning it needs all its rows at once.
            let whole = unsafe { (self.0.vips_image_copy_memory)(picture.raw) };
            picture = self.held(whole)?.with(self.0.vips_rot, angle)?;
        }
        if mirrored {
            picture = picture.with(self.0.vips_flip, HORIZONTAL)?;
        }
        if side.is_none() {
            while picture.bands() > 1 && picture.has_alpha() {
                let colours = picture.bands() - 1;
                picture = picture.step(|from, to| {
                    // SAFETY: as in `with`; the option is a number.
                    unsafe { (self.0.vips_extract_band)(from, to, 0, c"n".as_ptr(), colours, END) }
                })?;
            }
        }
        picture.in_srgb()?.pixels()
    }

    /// Without keeping its proportion, as the model was trained.
    pub fn resized(&self, from: &Pixels, width: usize, height: usize) -> Result<Pixels, Failure> {
        let side = |side: usize| c_int::try_from(side).map_err(told);
        let sizes = (side(from.width)?, side(from.height)?, side(from.bands)?);
        if from.data.len() != from.width * from.height * from.bands {
            return Err("Input image exceeds pixel limit".to_owned());
        }
        let (data, length) = (from.data.as_ptr(), from.data.len());
        // SAFETY: the bytes are the ones of an image of that size, and they are copied.
        let picture = self.held(unsafe {
            (self.0.vips_image_new_from_memory_copy)(data, length, sizes.0, sizes.1, sizes.2, UCHAR)
        })?;
        // SAFETY: the name is one of the library. It is an object, that `Picture` lets go too.
        let bicubic = self.held(unsafe { (self.0.vips_interpolate_new)(c"bicubic".as_ptr()) })?;
        let across = width as f64 / from.width as f64;
        let down = height as f64 / from.height as f64;
        let picture = picture.step(|from, to| {
            let name = c"interpolate".as_ptr();
            // SAFETY: as in `with`; the option is an object that lives through the call.
            unsafe {
                (self.0.vips_affine)(from, to, across, 0.0, 0.0, down, name, bicubic.raw, END)
            }
        })?;
        picture.pixels()
    }
}

/// How many times smaller a JPEG is opened when it is going to be `times` smaller.
fn shrink(times: f64) -> c_int {
    let whole = [8, 4, 2]
        .into_iter()
        .find(|whole| times >= f64::from(*whole));
    match whole {
        // One row less than it should have, otherwise.
        Some(whole) if times.trunc() == f64::from(whole) => whole / 2,
        Some(whole) => whole,
        None => 1,
    }
}

impl<'a> Picture<'a> {
    fn property(&self, get: Property) -> c_int {
        // SAFETY: a picture of the library.
        unsafe { get(self.raw) }
    }

    fn sides(&self) -> (c_int, c_int) {
        let library = &self.library.0;
        (
            self.property(library.vips_image_get_width),
            self.property(library.vips_image_get_height),
        )
    }

    fn bands(&self) -> c_int {
        self.property(self.library.0.vips_image_get_bands)
    }

    fn has_alpha(&self) -> bool {
        self.property(self.library.0.vips_image_hasalpha) != 0
    }

    fn space(&self) -> c_int {
        self.property(self.library.0.vips_image_get_interpretation)
    }

    fn has(&self, name: &CStr) -> bool {
        // SAFETY: a picture of the library and a text that ends.
        unsafe { (self.library.0.vips_image_get_typeof)(self.raw, name.as_ptr()) != 0 }
    }

    fn number(&self, name: &CStr) -> Option<c_int> {
        let mut number = 0;
        // SAFETY: as in `has`, with a place for the number.
        let found = self.has(name)
            && unsafe {
                (self.library.0.vips_image_get_int)(self.raw, name.as_ptr(), &raw mut number) == 0
            };
        found.then_some(number)
    }

    fn step(&self, run: impl FnOnce(Raw, *mut Raw) -> c_int) -> Result<Picture<'a>, Failure> {
        let mut out = null_mut();
        self.library.done(run(self.raw, &raw mut out))?;
        self.library.held(out)
    }

    fn with(&self, step: StepOf, value: c_int) -> Result<Picture<'a>, Failure> {
        // SAFETY: a picture of the library, a place for another and a list without options.
        self.step(|from, to| unsafe { step(from, to, value, END) })
    }

    /// How many times smaller each side has to be to fit. They differ when one is so short that
    /// it would be left without pixels.
    fn shrinks(&self, side: f64) -> (f64, f64) {
        let (width, height) = self.sides();
        let (width, height) = (f64::from(width), f64::from(height));
        let times = (width / side).max(height / side).max(1.0);
        (times.min(width), times.min(height))
    }

    /// The factor of both sides for the loader, which takes a single one.
    fn times(&self, side: f64) -> f64 {
        let (across, down) = self.shrinks(side);
        across.min(down)
    }

    fn in_device_space(self) -> Result<Picture<'a>, Failure> {
        let space = self.space();
        let target = match space {
            RGB16 => c"p3",
            _ => c"srgb",
        };
        let transform = self.library.0.vips_icc_transform;
        let intent = c"intent".as_ptr();
        if self.has(c"icc-profile-data") && space != LABS && space != GREY16 {
            let depth: c_int = if space == RGB16 { 16 } else { 8 };
            // SAFETY: as in `with`; the options are a truth and two numbers.
            let turned = self.step(|from, to| unsafe {
                let (embedded, bits) = (c"embedded".as_ptr(), c"depth".as_ptr());
                transform(
                    from,
                    to,
                    target.as_ptr(),
                    embedded,
                    1 as c_int,
                    bits,
                    depth,
                    intent,
                    PERCEPTUAL,
                    END,
                )
            });
            // A profile that is no good is as if there were none.
            return Ok(turned.unwrap_or(self));
        }
        if space != CMYK {
            return Ok(self);
        }
        // SAFETY: as in `with`; the options are a text and a number.
        self.step(|from, to| unsafe {
            let (name, profile) = (c"input_profile".as_ptr(), c"cmyk".as_ptr());
            transform(
                from,
                to,
                target.as_ptr(),
                name,
                profile,
                intent,
                PERCEPTUAL,
                END,
            )
        })
    }

    fn reduced(&self, (across, down): (f64, f64)) -> Result<Picture<'a>, Failure> {
        let library = &self.library.0;
        let format = self.property(library.vips_image_get_format);
        // SAFETY: a picture of the library, a place for another and a list without options.
        let alone = |step: Step| move |from, to| unsafe { step(from, to, END) };
        let scaled = |from, to| {
            let (scale, vscale) = (1.0 / across, 1.0 / down);
            let name = c"vscale".as_ptr();
            // SAFETY: the same, with the scale; the option is a number.
            unsafe { (library.vips_resize)(from, to, scale, name, vscale, END) }
        };
        if across == 1.0 && down == 1.0 {
            return self.with(library.vips_cast, format);
        }
        if !self.has_alpha() {
            return self.step(scaled);
        }
        let ready = self.step(alone(library.vips_premultiply))?;
        let smaller = ready.with(library.vips_cast, format)?.step(scaled)?;
        let back = smaller.step(alone(library.vips_unpremultiply))?;
        back.with(library.vips_cast, format)
    }

    fn in_srgb(self) -> Result<Picture<'a>, Failure> {
        let library = &self.library.0;
        let picture = match self.space() {
            RGB16 | GREY16 => self.with(library.vips_cast, USHORT)?,
            _ => self,
        };
        let space = picture.space();
        if space == SRGB {
            return Ok(picture);
        }
        picture.step(|from, to| {
            let name = c"source_space".as_ptr();
            // SAFETY: as in `with`; the option is a number.
            unsafe { (library.vips_colourspace)(from, to, SRGB, name, space, END) }
        })
    }

    fn pixels(&self) -> Result<Pixels, Failure> {
        let library = &self.library.0;
        let picture = self.with(library.vips_cast, UCHAR)?;
        let mut size = 0;
        // SAFETY: a picture of the library and a place for the size. The bytes are that many, and
        // they are let go once copied.
        let data = unsafe {
            let bytes = (library.vips_image_write_to_memory)(picture.raw, &raw mut size);
            if bytes.is_null() {
                return Err(self.library.failed());
            }
            let data = std::slice::from_raw_parts(bytes, size).to_vec();
            (library.g_free)(bytes.cast());
            data
        };
        let side = |side: c_int| usize::try_from(side).unwrap_or_default();
        let (width, height) = picture.sides();
        Ok(Pixels {
            width: side(width),
            height: side(height),
            bands: side(picture.bands()),
            // SAFETY: a picture of the library.
            density: unsafe { (library.vips_image_get_yres)(picture.raw) },
            data,
        })
    }
}

#[cfg(test)]
mod tests;
