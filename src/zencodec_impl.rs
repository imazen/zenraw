//! `zencodec` 0.2 trait implementations for native `zenraw`.
//!
//! Preserves all zencodec contracts:
//! - `DNG_FORMAT` and `RAW_FORMAT` `ImageFormatDefinition`s
//! - Adapter-owned `OrientationHint` (`Preserve` default, `Correct`, `ExactTransform`, `CorrectAndTransform`)
//! - `RawIncremental` with preflight admission + `OnceLock` header probe caching
//! - `ResourceEstimate` heuristics (`estimate_decode_resources`)
//! - Cooperative `how_far::Pulse` / `SharedPulse` cancellation

use alloc::borrow::Cow;
use alloc::string::ToString;
use alloc::sync::Arc;

use whereat::{At, at};
use zencodec::advanced::ImageFormatDefinition;
use zencodec::decode::{
    BatchMeta, Decode, DecodeCapabilities, DecodeOutput, DecodeRowSink, Event, IncrementalDecode,
    Input, InputRequest, OutputInfo, Progress, SinkError, StepError, Unsupported,
};
use zencodec::{
    CodecError, ImageFormat, ImageInfo, ImageSequence, Orientation, OrientationHint, ResourceLimits,
};
use zenpixels::PixelFormat;

use crate::error::{RawError, RawLimitKind};
use crate::observation::observation;
use crate::{AllocPref, DecodeLimits, FileFormat, OutputMode, RawDecodeConfig, RawInfo, classify};

fn wrap_err(e: At<RawError>) -> At<CodecError> {
    CodecError::of(e)
}

fn wrap_limit(e: zencodec::LimitExceeded) -> RawError {
    RawError::LimitExceeded(RawLimitKind::from_zencodec(e.kind()), e.to_string())
}

fn alloc_pref_from_zencodec(p: zencodec::resources::AllocPreference) -> AllocPref {
    match p {
        zencodec::resources::AllocPreference::Fallible => AllocPref::Fallible,
        zencodec::resources::AllocPreference::Infallible => AllocPref::Infallible,
        _ => AllocPref::CodecDefault,
    }
}

/// `ImageFormatDefinition` for Adobe DNG files.
pub static DNG_FORMAT: ImageFormatDefinition = ImageFormatDefinition::new(
    "dng",
    None,
    "Digital Negative",
    "dng",
    &["dng"],
    "image/x-adobe-dng",
    &["image/x-adobe-dng", "image/x-dng"],
    false,
    false,
    true,
    true,
    1024,
    detect_dng,
);

/// `ImageFormatDefinition` for camera RAW files.
pub static RAW_FORMAT: ImageFormatDefinition = ImageFormatDefinition::new(
    "raw",
    None,
    "Camera RAW",
    "raw",
    &[
        "cr2", "nef", "arw", "rw2", "rwl", "pef", "orf", "raf", "mos",
    ],
    "image/x-raw",
    &["image/x-raw", "image/x-dcraw"],
    false,
    false,
    true,
    true,
    16,
    detect_raw,
);

fn detect_dng(data: &[u8]) -> bool {
    matches!(classify(data), FileFormat::Dng | FileFormat::AppleDng)
}

fn detect_raw(data: &[u8]) -> bool {
    let f = classify(data);
    f.is_raw() && !matches!(f, FileFormat::Dng | FileFormat::AppleDng)
}

fn detect_format(data: &[u8]) -> ImageFormat {
    if detect_dng(data) {
        ImageFormat::Custom(&DNG_FORMAT)
    } else {
        ImageFormat::Custom(&RAW_FORMAT)
    }
}

fn build_image_info(data: &[u8], raw_info: RawInfo, available: u64) -> crate::Result<ImageInfo> {
    let format = detect_format(data);
    let orientation = Orientation::from_exif(raw_info.orientation() as u8).unwrap_or_default();

    let mut info = ImageInfo::new(raw_info.width(), raw_info.height(), format)
        .with_sequence(ImageSequence::Single)
        .with_orientation(orientation);

    if let Some(bd) = raw_info.bit_depth() {
        info = info.with_bit_depth(bd);
    }
    if let Some(xmp) = raw_info.xmp() {
        let bytes = raw_info
            .heap_bytes()
            .saturating_add(xmp.len() as u64)
            .saturating_add(32);
        if bytes > available {
            return Err(at!(RawError::LimitExceeded(
                RawLimitKind::Memory,
                alloc::format!("RAW metadata conversion needs {bytes} bytes, limit is {available}")
            )));
        }
        info = info.with_xmp(xmp.as_bytes());
    }
    Ok(info)
}

fn xmp_bytes(info: &ImageInfo) -> u64 {
    info.embedded_metadata
        .xmp
        .as_ref()
        .map_or(0, |xmp| xmp.len() as u64 + 32)
}

fn hint_bakes(hint: OrientationHint) -> bool {
    !matches!(hint, OrientationHint::Preserve)
}

fn resolve_orientation(hint: OrientationHint, intrinsic: Orientation) -> Orientation {
    match hint {
        OrientationHint::Preserve => Orientation::Identity,
        OrientationHint::Correct => intrinsic,
        OrientationHint::ExactTransform(t) => t,
        OrientationHint::CorrectAndTransform(t) => intrinsic.then(t),
        _ => Orientation::Identity,
    }
}

fn report_probe_for_hint(mut info: ImageInfo, hint: OrientationHint) -> ImageInfo {
    if !hint_bakes(hint) {
        return info;
    }
    let resolved = resolve_orientation(hint, info.orientation);
    let (ow, oh) = resolved.output_dimensions(info.width, info.height);
    info.width = ow;
    info.height = oh;
    info.with_orientation(Orientation::Identity)
}

fn apply_orientation_to_output_pulse(
    output: DecodeOutput,
    resolved: Orientation,
    alloc_pref: AllocPref,
    pulse: &dyn how_far::Pulse,
) -> crate::Result<DecodeOutput> {
    let (buf, mut details) = output.into_parts();
    let exif_code = u16::from(resolved.to_exif());
    let buf = if resolved.is_identity() {
        crate::progress::total(pulse, 0);
        buf
    } else {
        whereat::at_crate!(zenraw_develop::orient::apply_orientation_pixelbuf(
            buf, exif_code, alloc_pref, pulse
        ))
        .map_err(|e| e.map_error(RawError::from))?
    };
    details.info.width = buf.width();
    details.info.height = buf.height();
    details.info = details.info.with_orientation(Orientation::Identity);
    Ok(DecodeOutput::from_parts(buf, details))
}

static DECODE_DESCRIPTORS: &[PixelFormat] = &[
    PixelFormat::RGB16_SRGB,
    PixelFormat::RGB8_SRGB,
    PixelFormat::RGBF32_LINEAR,
];

static RAW_DECODE_CAPABILITIES: DecodeCapabilities = DecodeCapabilities::EMPTY
    .with_incremental(true)
    .with_xmp(true)
    .with_stop(true)
    .with_enforces_max_pixels(true)
    .with_enforces_max_memory(true)
    .with_enforces_max_input_bytes(true)
    .with_inventory(cfg!(feature = "inventory"));

/// RAW/DNG decoder config implementing [`zencodec::decode::DecoderConfig`].
#[derive(Clone, Debug, Default)]
pub struct RawDecoderConfig {
    inner: RawDecodeConfig,
}

impl RawDecoderConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn from_config(config: RawDecodeConfig) -> Self {
        Self { inner: config }
    }
}

impl zencodec::decode::DecoderConfig for RawDecoderConfig {
    type Error = At<CodecError>;
    type Job<'a> = RawDecodeJob;

    fn formats() -> &'static [ImageFormat] {
        static FORMATS: [ImageFormat; 2] = [
            ImageFormat::Custom(&DNG_FORMAT),
            ImageFormat::Custom(&RAW_FORMAT),
        ];
        &FORMATS
    }

    fn supported_pixel_formats() -> &'static [PixelFormat] {
        DECODE_DESCRIPTORS
    }

    fn capabilities() -> &'static DecodeCapabilities {
        &RAW_DECODE_CAPABILITIES
    }

    fn estimate_decode_resources(
        &self,
        image: &zencodec::estimate::ImageCharacteristics,
        compute: &zencodec::estimate::ComputeEnvironment,
    ) -> zencodec::estimate::ResourceEstimate {
        use zencodec::estimate::{ResourceEstimate, ThreadingInformation};

        let pixels = image.pixels();
        // ImageCharacteristics describes the output geometry. It has no
        // sensor layout or opcode sizes, so size the frame terms for four
        // floating-point sensor planes and the largest development stage.
        let row = u64::from(image.width().max(image.height()));
        let peak = pixels
            .saturating_mul(64)
            .saturating_add(row * 96)
            .saturating_add(4 << 20);
        let wall_ms = pixels / 17_000;

        ResourceEstimate::new(peak, wall_ms)
            .with_threading(ThreadingInformation::SERIAL)
            .at_cores(compute.cores())
    }

    fn job<'a>(self) -> Self::Job<'a> {
        RawDecodeJob {
            config: self.inner,
            pulse: None,
            limits: ResourceLimits::default(),
            orientation: OrientationHint::Preserve,
            incremental_probe: None,
            reserves_input: false,
        }
    }
}

/// Per-operation decode job for RAW/DNG files.
pub struct RawDecodeJob {
    config: RawDecodeConfig,
    pulse: Option<how_far::SharedPulse>,
    limits: ResourceLimits,
    orientation: OrientationHint,
    incremental_probe: Option<Arc<std::sync::OnceLock<ImageInfo>>>,
    reserves_input: bool,
}

impl RawDecodeJob {
    fn effective_parse_limits(&self) -> DecodeLimits {
        let native = self.config.limits();
        let alloc = match alloc_pref_from_zencodec(self.limits.prefer_fallible_allocations) {
            AllocPref::CodecDefault => native.alloc_pref(),
            explicit => explicit,
        };
        native
            .clone()
            .with_max_input_bytes(
                native
                    .max_input_bytes()
                    .min(self.limits.max_input_bytes.unwrap_or(u64::MAX)),
            )
            .with_max_memory_bytes(
                native
                    .max_memory_bytes()
                    .min(self.limits.max_memory_bytes.unwrap_or(u64::MAX)),
            )
            .with_max_pixels(
                native
                    .max_pixels()
                    .min(self.limits.max_pixels.unwrap_or(u64::MAX)),
            )
            .with_alloc_pref(alloc)
    }

    fn probe_raw_info(
        &self,
        data: &[u8],
        limits: &DecodeLimits,
        pulse: &dyn how_far::Pulse,
    ) -> Result<RawInfo, At<CodecError>> {
        let info = crate::probe_inner(
            data,
            limits,
            self.config.develop_config().apply_crop(),
            pulse,
        )
        .map_err(wrap_err)?;
        self.limits
            .check_dimensions(info.width(), info.height())
            .map_err(|e| wrap_err(at!(wrap_limit(e))))?;
        Ok(info)
    }
}

impl<'a> zencodec::decode::DecodeJob<'a> for RawDecodeJob {
    type Error = At<CodecError>;
    type Dec = RawDecoder<'a>;
    type StreamDec = Unsupported<At<CodecError>>;
    type AnimationFrameDec = Unsupported<At<CodecError>>;

    fn with_pulse(mut self, pulse: how_far::SharedPulse) -> Self {
        self.pulse = Some(pulse);
        self
    }

    fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    fn with_orientation(mut self, hint: OrientationHint) -> Self {
        self.orientation = hint;
        self
    }

    #[cfg(feature = "inventory")]
    fn inventory(
        &self,
        data: &[u8],
    ) -> Result<zencodec::inventory::Inventory, At<zencodec::CodecError>> {
        let obs = observation(self.pulse.as_ref(), None);
        let stop: &dyn enough::Stop = &obs;
        enough::Stop::check(stop).map_err(|r| zencodec::CodecError::of(at!(RawError::from(r))))?;
        self.limits
            .check_input_size(data.len() as u64)
            .map_err(|e| {
                use zencodec::errors::CategorizedError;
                at!(zencodec::CodecError::from_parts(
                    Some("zenraw"),
                    e.category(),
                    alloc::boxed::Box::new(e)
                ))
            })?;
        match crate::inventory::inventory(data, detect_format(data), stop) {
            Ok(inv) => Ok(inv),
            Err(crate::inventory::Failed::Stopped(reason)) => {
                Err(zencodec::CodecError::of(at!(RawError::from(reason))))
            }
            Err(crate::inventory::Failed::Parts(e)) => {
                use zencodec::errors::CategorizedError;
                Err(at!(zencodec::CodecError::from_parts(
                    Some("zenraw"),
                    e.category(),
                    alloc::boxed::Box::new(e)
                )))
            }
        }
    }

    fn probe(&self, data: &[u8]) -> Result<ImageInfo, Self::Error> {
        let obs = observation(self.pulse.as_ref(), None);
        enough::Stop::check(&obs).map_err(|r| wrap_err(at!(RawError::from(r))))?;
        if let Some(cache) = &self.incremental_probe
            && let Some(info) = cache.get()
        {
            return Ok(info.clone());
        }
        let limits = self.effective_parse_limits();
        let retained = if self.reserves_input {
            data.len() as u64
        } else {
            0
        };
        let available = limits.max_memory_bytes().saturating_sub(retained);
        let info = self.probe_raw_info(data, &limits.with_max_memory_bytes(available), &obs)?;
        let info = build_image_info(data, info, available).map_err(wrap_err)?;
        let info = report_probe_for_hint(info, self.orientation);
        if let Some(cache) = &self.incremental_probe {
            let _ = cache.set(info.clone());
        }
        Ok(info)
    }

    fn output_info(&self, data: &[u8]) -> Result<OutputInfo, Self::Error> {
        let obs = observation(self.pulse.as_ref(), None);
        enough::Stop::check(&obs).map_err(|r| wrap_err(at!(RawError::from(r))))?;
        let raw_info = self.probe_raw_info(data, &self.effective_parse_limits(), &obs)?;

        let fmt = self
            .config
            .develop_config()
            .output()
            .pixel_format(self.config.develop_config().target());
        let resolved = if hint_bakes(self.orientation) {
            let intrinsic =
                Orientation::from_exif(raw_info.orientation() as u8).unwrap_or_default();
            resolve_orientation(self.orientation, intrinsic)
        } else {
            Orientation::Identity
        };
        let (ow, oh) = resolved.output_dimensions(raw_info.width(), raw_info.height());
        Ok(OutputInfo::full_decode(ow, oh, fmt).with_orientation_applied(resolved))
    }

    fn decoder(
        self,
        data: Cow<'a, [u8]>,
        preferred: &[PixelFormat],
    ) -> Result<Self::Dec, Self::Error> {
        self.limits
            .check_input_size(data.len() as u64)
            .map_err(|e| wrap_err(at!(wrap_limit(e))))?;

        let out_mode = preferred_output(self.config.develop_config().output(), preferred);
        let native_limits = self.effective_parse_limits();
        let input_bytes = match &data {
            Cow::Owned(data) => data.capacity() as u64,
            Cow::Borrowed(data) if self.reserves_input => data.len() as u64,
            Cow::Borrowed(_) => 0,
        };
        let cached = self
            .incremental_probe
            .as_ref()
            .and_then(|cache| cache.get());
        let retained = input_bytes.saturating_add(cached.map_or(0, xmp_bytes));
        let remaining = native_limits.max_memory_bytes().saturating_sub(retained);
        let native_limits = native_limits.with_max_memory_bytes(remaining);

        let obs = observation(self.pulse.as_ref(), None);
        enough::Stop::check(&obs).map_err(|r| wrap_err(at!(RawError::from(r))))?;
        let info = self.probe_raw_info(&data, &native_limits, &obs)?;

        let bpp = out_mode
            .pixel_format(self.config.develop_config().target())
            .bytes_per_pixel() as u64;
        let est_bytes = u64::from(info.width())
            .saturating_mul(u64::from(info.height()))
            .saturating_mul(bpp);
        self.limits
            .check_memory(est_bytes)
            .map_err(|e| wrap_err(at!(wrap_limit(e))))?;

        drop(obs);
        let config = self
            .config
            .with_output(out_mode)
            .with_limits(native_limits)
            .with_orientation(false);
        Ok(RawDecoder {
            data,
            config,
            pulse: self.pulse,
            orientation: self.orientation,
        })
    }

    fn wrap_sink_error(error: SinkError) -> Self::Error {
        wrap_err(at!(RawError::Io(error.to_string())))
    }

    fn push_decoder(
        self,
        data: Cow<'a, [u8]>,
        sink: &mut dyn DecodeRowSink,
        preferred: &[PixelFormat],
    ) -> Result<OutputInfo, Self::Error> {
        let (output, applied) = self
            .decoder(data, preferred)?
            .decode_with_orientation()
            .map_err(wrap_err)?;
        let pixels = output.pixels();
        let (w, h) = (pixels.width(), pixels.height());
        let format = pixels.format().clone();

        sink.begin(w, h, format.clone())
            .map_err(Self::wrap_sink_error)?;
        sink.push_rows(BatchMeta::final_rows(0), pixels)
            .map_err(Self::wrap_sink_error)?;
        sink.finish().map_err(Self::wrap_sink_error)?;

        Ok(OutputInfo::full_decode(w, h, format).with_orientation_applied(applied))
    }

    fn streaming_decoder(
        self,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Self::StreamDec, Self::Error> {
        Err(wrap_err(at!(RawError::UnsupportedOperation(
            zencodec::UnsupportedOperation::RowLevelDecode
        ))))
    }

    fn animation_frame_decoder(
        self,
        _data: Cow<'a, [u8]>,
        _preferred: &[PixelFormat],
    ) -> Result<Self::AnimationFrameDec, Self::Error> {
        Err(wrap_err(at!(RawError::UnsupportedOperation(
            zencodec::UnsupportedOperation::AnimationDecode
        ))))
    }

    fn dyn_incremental_decoder(
        self,
        preferred: &[PixelFormat],
    ) -> Result<
        alloc::boxed::Box<zencodec::decode::DynIncrementalDecoder>,
        zencodec::decode::BoxedError,
    > {
        Ok(zencodec::decode::erase_incremental(RawIncremental::new(
            self, preferred,
        )))
    }
}

struct RawIncremental {
    inner: zencodec::helpers::WholeFileIncremental<RawDecodeJob>,
    probe_job: RawDecodeJob,
    admission: ResourceLimits,
    output_bytes_per_pixel: u64,
    estimated_output: u64,
    need: [InputRequest; 1],
    needs_input: bool,
    header_ready: bool,
}

impl RawIncremental {
    fn new(mut job: RawDecodeJob, preferred: &[PixelFormat]) -> Self {
        job.incremental_probe = Some(Arc::new(std::sync::OnceLock::new()));
        job.reserves_input = true;
        let out_mode = preferred_output(job.config.develop_config().output(), preferred);
        let output_bytes_per_pixel = out_mode
            .pixel_format(job.config.develop_config().target())
            .bytes_per_pixel() as u64;
        let probe_job = RawDecodeJob {
            config: RawDecodeConfig::new()
                .with_limits(job.config.limits().clone())
                .with_crop(job.config.develop_config().apply_crop()),
            pulse: job.pulse.clone(),
            limits: job.limits,
            orientation: job.orientation,
            incremental_probe: job.incremental_probe.clone(),
            reserves_input: true,
        };
        let effective = job.effective_parse_limits();
        let admission = job
            .limits
            .with_max_input_bytes(effective.max_input_bytes())
            .with_max_memory(effective.max_memory_bytes());
        Self {
            inner: zencodec::helpers::WholeFileIncremental::new(job, preferred),
            probe_job,
            admission,
            output_bytes_per_pixel,
            estimated_output: 0,
            need: [InputRequest::at_least(0, 1)],
            needs_input: false,
            header_ready: false,
        }
    }

    fn admit_size(&self, bytes: u64) -> Result<(), At<CodecError>> {
        self.admission
            .check_input_size(bytes)
            .map_err(|e| wrap_err(at!(wrap_limit(e))))?;
        let retained = bytes.checked_add(self.estimated_output).ok_or_else(|| {
            wrap_err(at!(RawError::OutOfMemory(
                "RAW input/output size overflows".into()
            )))
        })?;
        self.admission
            .check_memory(retained)
            .map_err(|e| wrap_err(at!(wrap_limit(e))))?;
        if bytes > isize::MAX as u64 {
            return Err(wrap_err(at!(RawError::OutOfMemory(
                "whole RAW input exceeds addressable buffer size".into(),
            ))));
        }
        Ok(())
    }
}

impl IncrementalDecode for RawIncremental {
    type Error = At<CodecError>;

    fn step(
        &mut self,
        input: Input<'_>,
        sink: &mut dyn DecodeRowSink,
        pulse: Option<&dyn how_far::Pulse>,
    ) -> Result<Progress, StepError<Self::Error>> {
        let observer = pulse.unwrap_or(&how_far::NoPulse);
        observer.check()?;
        enough::Stop::check(&observation(self.probe_job.pulse.as_ref(), None))
            .map_err(|reason| StepError::Codec(wrap_err(at!(RawError::from(reason)))))?;

        if let Some(total) = input.total_len {
            self.admit_size(total).map_err(StepError::Codec)?;
        }
        if !input.bytes.is_empty() {
            let end = input
                .offset
                .checked_add(input.bytes.len() as u64)
                .ok_or_else(|| {
                    StepError::Codec(wrap_err(at!(RawError::OutOfMemory(
                        "RAW input window end overflows".into(),
                    ))))
                })?;
            self.admit_size(end).map_err(StepError::Codec)?;
        }

        let mut incomplete_probe = self.inner.info().is_none() && input.offset != 0;
        if self.inner.info().is_none() && input.offset == 0 {
            match zencodec::decode::DecodeJob::probe(&self.probe_job, input.bytes) {
                Ok(info) => {
                    let bytes = u64::from(info.width)
                        .checked_mul(u64::from(info.height))
                        .and_then(|n| n.checked_mul(self.output_bytes_per_pixel))
                        .ok_or_else(|| {
                            StepError::Codec(wrap_err(at!(RawError::OutOfMemory(
                                "RAW output size overflows".into(),
                            ))))
                        })?;
                    self.probe_job
                        .limits
                        .check_memory(bytes)
                        .map_err(|e| StepError::Codec(wrap_err(at!(wrap_limit(e)))))?;
                    self.estimated_output = bytes.saturating_add(xmp_bytes(&info));
                    self.admit_size(input.total_len.unwrap_or(input.end()))
                        .map_err(StepError::Codec)?;
                }
                Err(e)
                    if matches!(
                        zencodec::errors::CategorizedError::category(e.error()),
                        zencodec::ErrorCategory::Resource(_)
                            | zencodec::ErrorCategory::Stopped(_)
                            | zencodec::ErrorCategory::Internal(_)
                    ) =>
                {
                    return Err(StepError::Codec(e));
                }
                Err(e) if input.reaches_end() => return Err(StepError::Codec(e)),
                Err(_) => incomplete_probe = true,
            }
        }

        let progress = if incomplete_probe {
            Progress::need(0)
        } else {
            self.inner.step(input, sink, pulse)?
        };
        observer.check()?;
        enough::Stop::check(&observation(self.probe_job.pulse.as_ref(), None))
            .map_err(|reason| StepError::Codec(wrap_err(at!(RawError::from(reason)))))?;

        self.header_ready = self.inner.info().is_some();
        self.needs_input = matches!(progress.event, Event::Need);
        if self.needs_input {
            let input_cap = self.admission.max_input_bytes.unwrap_or(u64::MAX);
            let input_ceiling = if input.total_len.is_none() {
                input_cap.saturating_add(1)
            } else {
                input_cap
            };
            let memory_ceiling = self
                .admission
                .max_memory_bytes
                .unwrap_or(u64::MAX)
                .saturating_sub(self.estimated_output);
            let ceiling = input_ceiling.min(memory_ceiling).min(isize::MAX as u64);
            let wanted = if incomplete_probe {
                input
                    .total_len
                    .unwrap_or_else(|| {
                        let held = if input.offset == 0 {
                            input.bytes.len() as u64
                        } else {
                            0
                        };
                        held.saturating_mul(2).max(4096).max(held.saturating_add(1))
                    })
                    .min(ceiling)
            } else {
                match self.inner.requested().first() {
                    Some(InputRequest::AtLeast { min_len, .. }) => (*min_len as u64).min(ceiling),
                    _ => ceiling,
                }
            };
            if input.offset == 0 && wanted <= input.bytes.len() as u64 {
                if self.admission.max_memory_bytes.is_some() && ceiling == memory_ceiling {
                    return Err(StepError::Codec(wrap_err(at!(RawError::LimitExceeded(
                        RawLimitKind::Memory,
                        "RAW input needs EOF confirmation within the memory budget".into(),
                    )))));
                }
                return Err(StepError::Codec(wrap_err(at!(RawError::OutOfMemory(
                    "whole RAW input leaves no addressable EOF lookahead".into(),
                )))));
            }
            self.need = [InputRequest::at_least(0, wanted as usize)];
        }
        Ok(progress)
    }

    fn streams_before_eof(&self) -> Option<bool> {
        Some(false)
    }

    fn requested(&self) -> &[InputRequest] {
        if self.needs_input { &self.need } else { &[] }
    }

    fn info(&self) -> Option<&ImageInfo> {
        if self.header_ready {
            self.inner.info()
        } else {
            None
        }
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        self.inner.output_pixel_format()
    }
}

/// One-shot RAW/DNG decoder.
pub struct RawDecoder<'a> {
    data: Cow<'a, [u8]>,
    config: RawDecodeConfig,
    pulse: Option<how_far::SharedPulse>,
    orientation: OrientationHint,
}

fn preferred_output(configured: OutputMode, preferred: &[PixelFormat]) -> OutputMode {
    let linear_layout = PixelFormat::RGBF32_LINEAR.layout();
    if configured != OutputMode::LinearExtended
        && preferred.iter().any(|fmt| fmt.layout() == linear_layout)
    {
        OutputMode::Linear
    } else {
        configured
    }
}

impl RawDecoder<'_> {
    fn decode_with_orientation(self) -> crate::Result<(DecodeOutput, Orientation)> {
        let obs = observation(self.pulse.as_ref(), None);
        let mut progress =
            crate::progress::Sequence::new(&obs, &["Decode RAW", "Output orientation"]);
        let result = (|| {
            let output =
                progress.run(|pulse| crate::decode(&self.data, &self.config, Some(pulse)))?;
            let (buf, raw_info) = output.into_parts();
            let output_bytes = u64::from(buf.width())
                .saturating_mul(u64::from(buf.height()))
                .saturating_mul(buf.format().bytes_per_pixel() as u64);
            let max = self.config.limits().max_memory_bytes();
            let info = build_image_info(&self.data, raw_info, max.saturating_sub(output_bytes))?;
            let decoded = DecodeOutput::new(buf, info);
            if hint_bakes(self.orientation) {
                let applied = resolve_orientation(self.orientation, decoded.info().orientation);
                if !applied.is_identity() {
                    let oriented = output_bytes
                        .saturating_mul(2)
                        .saturating_add(xmp_bytes(decoded.info()));
                    if oriented > max {
                        return Err(at!(RawError::LimitExceeded(
                            RawLimitKind::Memory,
                            alloc::format!(
                                "RAW orientation needs {oriented} bytes, limit is {max}"
                            ),
                        )));
                    }
                }
                let baked = progress.run(|pulse| {
                    apply_orientation_to_output_pulse(
                        decoded,
                        applied,
                        self.config.limits().alloc_pref(),
                        pulse,
                    )
                })?;
                Ok((baked, applied))
            } else {
                progress.skip();
                Ok((decoded, Orientation::Identity))
            }
        })();
        progress.complete(result)
    }
}

impl Decode for RawDecoder<'_> {
    type Error = At<CodecError>;

    fn decode(self) -> Result<DecodeOutput, Self::Error> {
        self.decode_with_orientation()
            .map(|(output, _)| output)
            .map_err(wrap_err)
    }
}
