//! Task definitions, specifications, requirements, results, and state machine transitions.

pub use bytes::BytesMut;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use uuid::Uuid;

/// Zero-copy, high-performance byte buffer wrapping `bytes::Bytes` with transparent UTF-8 inspection.
#[derive(Clone, Default, Eq)]
#[repr(transparent)]
pub struct Bytes(pub bytes::Bytes);

impl Bytes {
    #[inline]
    pub const fn new() -> Self {
        Bytes(bytes::Bytes::new())
    }

    #[inline]
    pub fn copy_from_slice(data: &[u8]) -> Self {
        Bytes(bytes::Bytes::copy_from_slice(data))
    }

    #[inline]
    pub fn from_static(bytes: &'static [u8]) -> Self {
        Bytes(bytes::Bytes::from_static(bytes))
    }

    /// Returns the longest valid UTF-8 prefix as a string slice.
    ///
    /// This is the view behind `Deref<Target = str>`, so it can only borrow: when the buffer
    /// is not entirely valid UTF-8 (OEM code-page console output, a byte cap that cut a
    /// multibyte character) everything from the first invalid byte on is not visible here.
    /// It used to return `""` for the whole buffer, which silently erased the output. Use
    /// [`Bytes::to_string_lossy`] when the full content matters (forwarding, display, logging)
    /// and [`Bytes::try_as_str`] when invalid data must be detected.
    #[inline]
    pub fn as_str(&self) -> &str {
        match std::str::from_utf8(&self.0) {
            Ok(s) => s,
            Err(e) => std::str::from_utf8(&self.0[..e.valid_up_to()]).unwrap_or(""),
        }
    }

    /// Returns the whole buffer as `&str`, or `None` if it is not valid UTF-8.
    #[inline]
    pub fn try_as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    /// Returns the whole buffer as text, replacing invalid UTF-8 sequences with U+FFFD.
    /// Borrows (no allocation) when the buffer is valid UTF-8.
    #[inline]
    pub fn to_string_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    #[inline]
    pub fn slice(&self, range: impl std::ops::RangeBounds<usize>) -> Self {
        Bytes(self.0.slice(range))
    }

    #[inline]
    pub fn into_bytes(self) -> bytes::Bytes {
        self.0
    }

    #[inline]
    pub fn inner(&self) -> &bytes::Bytes {
        &self.0
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl std::ops::Deref for Bytes {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for Bytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl AsRef<str> for Bytes {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::borrow::Borrow<[u8]> for Bytes {
    #[inline]
    fn borrow(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Ok(s) = std::str::from_utf8(&self.0) {
            write!(f, "{:?}", s)
        } else {
            write!(f, "{:?}", self.0)
        }
    }
}

impl fmt::Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_lossy())
    }
}

impl From<bytes::Bytes> for Bytes {
    #[inline]
    fn from(b: bytes::Bytes) -> Self {
        Bytes(b)
    }
}

impl From<Bytes> for bytes::Bytes {
    #[inline]
    fn from(b: Bytes) -> Self {
        b.0
    }
}

impl From<Vec<u8>> for Bytes {
    #[inline]
    fn from(v: Vec<u8>) -> Self {
        Bytes(bytes::Bytes::from(v))
    }
}

impl From<String> for Bytes {
    #[inline]
    fn from(s: String) -> Self {
        Bytes(bytes::Bytes::from(s))
    }
}

impl From<&str> for Bytes {
    #[inline]
    fn from(s: &str) -> Self {
        Bytes(bytes::Bytes::copy_from_slice(s.as_bytes()))
    }
}

impl From<&[u8]> for Bytes {
    #[inline]
    fn from(s: &[u8]) -> Self {
        Bytes(bytes::Bytes::copy_from_slice(s))
    }
}

impl PartialEq for Bytes {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

// String comparisons are byte-exact: a buffer that is not valid UTF-8 is never equal to any
// string (it used to compare equal to `""`).
impl PartialEq<str> for Bytes {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.0.as_ref() == other.as_bytes()
    }
}

impl PartialEq<&str> for Bytes {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.0.as_ref() == other.as_bytes()
    }
}

impl PartialEq<String> for Bytes {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.0.as_ref() == other.as_bytes()
    }
}

impl PartialEq<Bytes> for str {
    #[inline]
    fn eq(&self, other: &Bytes) -> bool {
        self.as_bytes() == other.0.as_ref()
    }
}

impl PartialEq<Bytes> for &str {
    #[inline]
    fn eq(&self, other: &Bytes) -> bool {
        self.as_bytes() == other.0.as_ref()
    }
}

impl PartialEq<Bytes> for String {
    #[inline]
    fn eq(&self, other: &Bytes) -> bool {
        self.as_bytes() == other.0.as_ref()
    }
}

impl std::ops::Index<usize> for Bytes {
    type Output = u8;
    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl FromIterator<u8> for Bytes {
    fn from_iter<T: IntoIterator<Item = u8>>(iter: T) -> Self {
        let vec: Vec<u8> = iter.into_iter().collect();
        Bytes(bytes::Bytes::from(vec))
    }
}

impl<'a> FromIterator<&'a u8> for Bytes {
    fn from_iter<T: IntoIterator<Item = &'a u8>>(iter: T) -> Self {
        let vec: Vec<u8> = iter.into_iter().copied().collect();
        Bytes(bytes::Bytes::from(vec))
    }
}

impl FromIterator<i32> for Bytes {
    fn from_iter<T: IntoIterator<Item = i32>>(iter: T) -> Self {
        let vec: Vec<u8> = iter.into_iter().map(|x| x as u8).collect();
        Bytes(bytes::Bytes::from(vec))
    }
}

impl std::hash::Hash for Bytes {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

pub mod bytes_serde {
    use super::Bytes;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S>(bytes: &Bytes, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if serializer.is_human_readable() {
            if let Ok(s) = std::str::from_utf8(bytes.as_bytes()) {
                serializer.serialize_str(s)
            } else {
                serializer.serialize_bytes(bytes.as_bytes())
            }
        } else {
            serializer.serialize_bytes(bytes.as_bytes())
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Bytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BytesVisitor;
        impl<'de> serde::de::Visitor<'de> for BytesVisitor {
            type Value = Bytes;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a byte array, slice, or string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(Bytes::copy_from_slice(v.as_bytes()))
            }

            fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(Bytes::copy_from_slice(v))
            }

            fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(Bytes::from(v))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut v = Vec::new();
                while let Some(b) = seq.next_element()? {
                    v.push(b);
                }
                Ok(Bytes::from(v))
            }
        }

        if deserializer.is_human_readable() {
            deserializer.deserialize_any(BytesVisitor)
        } else {
            deserializer.deserialize_byte_buf(BytesVisitor)
        }
    }
}

impl serde::Serialize for Bytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        bytes_serde::serialize(self, serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Bytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        bytes_serde::deserialize(deserializer)
    }
}

pub mod opt_bytes_serde {
    use super::Bytes;
    use serde::{Deserializer, Serializer};

    struct BytesRefWrapper<'a>(&'a Bytes);
    impl<'a> serde::Serialize for BytesRefWrapper<'a> {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            super::bytes_serde::serialize(self.0, serializer)
        }
    }

    pub fn serialize<S>(opt: &Option<Bytes>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match opt {
            Some(b) => serializer.serialize_some(&BytesRefWrapper(b)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Bytes>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OptBytesVisitor;
        impl<'de> serde::de::Visitor<'de> for OptBytesVisitor {
            type Value = Option<Bytes>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an optional byte sequence, string, or array")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                super::bytes_serde::deserialize(deserializer).map(Some)
            }
        }

        deserializer.deserialize_option(OptBytesVisitor)
    }
}

/// Strongly-typed unique identifier for a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(pub Uuid);

impl TaskId {
    /// Generates a new random (v4) TaskId.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Creates a TaskId from an existing UUID.
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Returns a reference to the inner UUID.
    pub fn as_uuid(&self) -> &Uuid {
        &self.0
    }

    /// Consumes self and returns the inner UUID.
    pub fn into_uuid(self) -> Uuid {
        self.0
    }
}

impl Default for TaskId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::str::FromStr for TaskId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(TaskId)
    }
}

/// Resource requirements and scheduling constraints for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRequirements {
    /// Minimum CPU cores required.
    pub cpu_cores: usize,
    /// Minimum system RAM required in MB.
    pub ram_mb: u64,
    /// Whether this task requires a GPU-capable worker.
    pub gpu_required: bool,
    /// Maximum allowable execution time in seconds before cancellation.
    pub timeout_secs: u64,
    /// Maximum allowable retries on worker failure. None inherits cluster default.
    #[serde(default)]
    pub max_retries: Option<u32>,
    /// Minimum GPU video memory required in MB. None omits any fixed VRAM threshold.
    #[serde(default)]
    pub vram_mb: Option<u64>,
    /// Optional scheduler-facing fields of later features (design 0082). Appended last: protocol
    /// version 10.
    #[serde(default)]
    pub extensions: Vec<Extension>,
}

impl Default for TaskRequirements {
    fn default() -> Self {
        Self {
            cpu_cores: 1,
            ram_mb: 512,
            gpu_required: false,
            timeout_secs: 60,
            max_retries: None,
            vram_mb: None,
            extensions: Vec::new(),
        }
    }
}

impl TaskRequirements {
    pub fn new(cpu_cores: usize, ram_mb: u64, gpu_required: bool, timeout_secs: u64) -> Self {
        Self {
            cpu_cores,
            ram_mb,
            gpu_required,
            timeout_secs,
            max_retries: None,
            vram_mb: None,
            extensions: Vec::new(),
        }
    }

    /// Helper for generic CPU tasks.
    pub fn generic(cpu_cores: usize, timeout_secs: u64) -> Self {
        Self {
            cpu_cores,
            ram_mb: 512,
            gpu_required: false,
            timeout_secs,
            max_retries: None,
            vram_mb: None,
            extensions: Vec::new(),
        }
    }

    /// Helper for GPU tasks.
    pub fn gpu(timeout_secs: u64) -> Self {
        Self {
            cpu_cores: 1,
            ram_mb: 1024,
            gpu_required: true,
            timeout_secs,
            max_retries: None,
            vram_mb: None,
            extensions: Vec::new(),
        }
    }

    /// Configures maximum retry attempts on worker failure or crash.
    pub fn with_max_retries(mut self, retries: u32) -> Self {
        self.max_retries = Some(retries);
        self
    }

    /// Configures minimum required GPU video memory in MB (`0` clears the constraint).
    pub fn with_vram_mb(mut self, vram_mb: u64) -> Self {
        if vram_mb > 0 {
            self.vram_mb = Some(vram_mb);
            self.gpu_required = true;
        } else {
            self.vram_mb = None;
        }
        self
    }

    /// Returns the required GPU video memory in MB, treating `None` as `0`.
    pub fn effective_vram_mb(&self) -> u64 {
        self.vram_mb.unwrap_or(0)
    }

    /// Returns `true` when GPU capability is required either explicitly or via positive `vram_mb`.
    pub fn requires_gpu_or_vram(&self) -> bool {
        self.gpu_required || self.effective_vram_mb() > 0
    }

    /// Validates the requirements specification.
    pub fn validate(&self) -> Result<(), String> {
        if self.timeout_secs == 0 {
            return Err("Task timeout_secs must be greater than 0".to_string());
        }
        Ok(())
    }
}

fn default_work_group_size() -> u32 {
    16
}

fn default_matrix_dim() -> u32 {
    64
}

fn default_test_name() -> String {
    "hash_compute".to_string()
}

fn default_iterations() -> u32 {
    100_000
}

// ============================================================================
// 3D Generation & Auto-Rigging Defaults and Specifications
// ============================================================================

fn default_3d_quality() -> String {
    "standard".to_string()
}

fn default_rig_preset() -> String {
    "biped".to_string()
}

fn default_embed_animations() -> Vec<String> {
    vec![
        "idle".to_string(),
        "walk".to_string(),
        "turnaround".to_string(),
    ]
}

fn default_export_texture() -> bool {
    true
}

/// Unified enumeration of supported 3D generative and procedural engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Engine3D {
    /// Automatic engine selection based on available worker capabilities.
    ///
    /// CPU-capable: on CPU-only nodes or when neural model weights/Python environment
    /// are absent, gracefully executes via Tier 0 pure-Rust Procedural SDF.
    #[default]
    Auto,

    /// Tier 0 pure-Rust Procedural Signed Distance Function (SDF) Marching Cubes engine.
    ///
    /// Executes fully in-process on CPU in < 50ms with zero Python or CUDA dependencies.
    Sdf,

    /// TripoSR feed-forward neural 3D reconstruction engine via Python subprocess.
    ///
    /// CPU-capable: executes on CPU nodes via TripoSR-CPU or GPU with hardware acceleration.
    TripoSr,

    /// Trellis structured neural radiance/mesh reconstruction engine.
    ///
    /// Requires GPU hardware acceleration.
    Trellis,
}

pub type Generative3DEngine = Engine3D;

impl Engine3D {
    /// Canonical lowercase string slice representing the engine.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Sdf => "sdf",
            Self::TripoSr => "triposr",
            Self::Trellis => "trellis",
        }
    }

    /// Returns true if this engine strictly requires GPU hardware execution.
    ///
    /// Note: `Auto`, `Sdf`, and `TripoSr` are CPU-capable. `Trellis` also returns `false`
    /// so CPU workers are eligible to evaluate and reject it immediately rather than
    /// stalling the task in queue on CPU-only clusters.
    pub const fn requires_gpu(&self) -> bool {
        match self {
            Self::Auto => false,
            Self::Sdf => false,
            Self::TripoSr => false,
            Self::Trellis => false,
        }
    }

    /// Returns true if this engine can execute on a CPU-only worker node.
    pub const fn is_cpu_capable(&self) -> bool {
        !self.requires_gpu()
    }

    /// Returns true if this is the Tier 0 procedural SDF engine.
    pub const fn is_procedural(&self) -> bool {
        matches!(self, Self::Sdf)
    }

    /// Returns true if this engine invokes an external Python runtime.
    pub const fn requires_python(&self) -> bool {
        matches!(self, Self::TripoSr | Self::Trellis)
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Ok(Self::Auto),
            "sdf" | "tier0_sdf" | "tier0" | "tier-0" | "procedural" | "procedural_sdf" => {
                Ok(Self::Sdf)
            }
            "triposr" | "tripo_sr" | "triposr-cuda" | "triposr-cpu" | "tripo" => Ok(Self::TripoSr),
            "trellis" => Ok(Self::Trellis),
            _ => Err(format!(
                "unknown 3D engine '{}'; valid engines are: auto, sdf, triposr",
                s.trim()
            )),
        }
    }
}

impl std::fmt::Display for Engine3D {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl std::ops::Deref for Engine3D {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl std::str::FromStr for Engine3D {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<&str> for Engine3D {
    type Error = String;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl TryFrom<String> for Engine3D {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.as_str().parse()
    }
}

impl From<Engine3D> for String {
    fn from(e: Engine3D) -> Self {
        e.as_str().to_string()
    }
}

impl From<&Engine3D> for String {
    fn from(e: &Engine3D) -> Self {
        e.as_str().to_string()
    }
}

impl Serialize for Engine3D {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Engine3D {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse::<Engine3D>().map_err(serde::de::Error::custom)
    }
}

/// Specification for local on-device 3D mesh generation from text prompt or input image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generative3DSpec {
    /// Optional natural language text prompt describing the 3D asset (e.g. "a low-poly treasure chest").
    pub prompt: Option<String>,
    /// Optional input image bytes (PNG, JPEG, WebP) for image-to-3D mesh reconstruction.
    pub image_data: Option<Bytes>,
    /// Generation fidelity / quality preset ("fast", "standard", "high"). Defaults to "standard".
    pub quality: String,
    /// Preferred generation engine ("sdf", "triposr", "auto", "trellis"). Defaults to None ("auto").
    pub engine_preference: Option<String>,
    /// Whether to generate and bake PBR UV texture maps into the output glTF asset. Defaults to true.
    pub export_texture: bool,
}

#[derive(Serialize, Deserialize)]
struct HumanGenerative3DSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    #[serde(
        default,
        with = "opt_bytes_serde",
        skip_serializing_if = "Option::is_none"
    )]
    image_data: Option<Bytes>,
    #[serde(default = "default_3d_quality")]
    quality: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engine_preference: Option<String>,
    #[serde(default = "default_export_texture")]
    pub export_texture: bool,
}

#[derive(Serialize, Deserialize)]
struct BinaryGenerative3DSpec {
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default, with = "opt_bytes_serde")]
    image_data: Option<Bytes>,
    #[serde(default = "default_3d_quality")]
    quality: String,
    #[serde(default)]
    engine_preference: Option<String>,
    #[serde(default = "default_export_texture")]
    pub export_texture: bool,
}

impl From<&Generative3DSpec> for HumanGenerative3DSpec {
    fn from(s: &Generative3DSpec) -> Self {
        Self {
            prompt: s.prompt.clone(),
            image_data: s.image_data.clone(),
            quality: s.quality.clone(),
            engine_preference: s.engine_preference.clone(),
            export_texture: s.export_texture,
        }
    }
}

impl From<HumanGenerative3DSpec> for Generative3DSpec {
    fn from(s: HumanGenerative3DSpec) -> Self {
        Self {
            prompt: s.prompt,
            image_data: s.image_data,
            quality: s.quality,
            engine_preference: s.engine_preference,
            export_texture: s.export_texture,
        }
    }
}

impl From<&Generative3DSpec> for BinaryGenerative3DSpec {
    fn from(s: &Generative3DSpec) -> Self {
        Self {
            prompt: s.prompt.clone(),
            image_data: s.image_data.clone(),
            quality: s.quality.clone(),
            engine_preference: s.engine_preference.clone(),
            export_texture: s.export_texture,
        }
    }
}

impl From<BinaryGenerative3DSpec> for Generative3DSpec {
    fn from(s: BinaryGenerative3DSpec) -> Self {
        Self {
            prompt: s.prompt,
            image_data: s.image_data,
            quality: s.quality,
            engine_preference: s.engine_preference,
            export_texture: s.export_texture,
        }
    }
}

impl Serialize for Generative3DSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            HumanGenerative3DSpec::from(self).serialize(serializer)
        } else {
            BinaryGenerative3DSpec::from(self).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for Generative3DSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            HumanGenerative3DSpec::deserialize(deserializer).map(Into::into)
        } else {
            BinaryGenerative3DSpec::deserialize(deserializer).map(Into::into)
        }
    }
}

impl Generative3DSpec {
    /// Creates a 3D generation spec from a text prompt with standard quality and texture export enabled.
    pub fn new_prompt(prompt: impl Into<String>) -> Self {
        Self {
            prompt: Some(prompt.into()),
            image_data: None,
            quality: default_3d_quality(),
            engine_preference: None,
            export_texture: true,
        }
    }

    /// Creates a 3D generation spec from an input image buffer.
    pub fn new_image(image_data: impl Into<Bytes>) -> Self {
        Self {
            prompt: None,
            image_data: Some(image_data.into()),
            quality: default_3d_quality(),
            engine_preference: Some("triposr".to_string()),
            export_texture: true,
        }
    }

    /// Sets the quality preset ("fast", "standard", "high").
    pub fn with_quality(mut self, quality: impl Into<String>) -> Self {
        self.quality = quality.into();
        self
    }

    /// Attempts to parse the effective 3D engine, returning an error for unknown engine names.
    pub fn try_engine(&self) -> Result<Engine3D, String> {
        match &self.engine_preference {
            Some(raw) => raw.parse::<Engine3D>(),
            None => Ok(Engine3D::Auto),
        }
    }

    /// Returns the effective 3D engine, defaulting to Engine3D::Auto if unset or unparsable.
    pub fn engine(&self) -> Engine3D {
        self.try_engine().unwrap_or(Engine3D::Auto)
    }

    /// Sets the engine preference ("sdf", "triposr", "auto", "trellis").
    pub fn with_engine(mut self, engine: impl Into<String>) -> Self {
        self.engine_preference = Some(engine.into());
        self
    }

    /// Sets whether UV textures should be baked and exported.
    pub fn with_export_texture(mut self, export_texture: bool) -> Self {
        self.export_texture = export_texture;
        self
    }
}

/// Specification for local automated skeleton rigging and animation synthesis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRigSpec {
    /// Input 3D mesh file bytes (glTF/GLB or OBJ binary format).
    pub input_mesh: Bytes,
    /// Target skeletal armature preset ("biped", "quadruped", "generic"). Defaults to "biped".
    pub rig_preset: String,
    /// Standard animation clips to synthesize and embed in the output glTF asset.
    pub embed_animations: Vec<String>,
    /// Preferred auto-rigging backend provider ("builtin", "blender"). Defaults to None ("builtin").
    pub preferred_provider: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct HumanAutoRigSpec {
    #[serde(with = "bytes_serde")]
    input_mesh: Bytes,
    #[serde(default = "default_rig_preset")]
    rig_preset: String,
    #[serde(default = "default_embed_animations")]
    embed_animations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preferred_provider: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct BinaryAutoRigSpec {
    #[serde(with = "bytes_serde")]
    input_mesh: Bytes,
    #[serde(default = "default_rig_preset")]
    rig_preset: String,
    #[serde(default = "default_embed_animations")]
    embed_animations: Vec<String>,
    #[serde(default)]
    preferred_provider: Option<String>,
}

impl From<&AutoRigSpec> for HumanAutoRigSpec {
    fn from(s: &AutoRigSpec) -> Self {
        Self {
            input_mesh: s.input_mesh.clone(),
            rig_preset: s.rig_preset.clone(),
            embed_animations: s.embed_animations.clone(),
            preferred_provider: s.preferred_provider.clone(),
        }
    }
}

impl From<HumanAutoRigSpec> for AutoRigSpec {
    fn from(s: HumanAutoRigSpec) -> Self {
        Self {
            input_mesh: s.input_mesh,
            rig_preset: s.rig_preset,
            embed_animations: s.embed_animations,
            preferred_provider: s.preferred_provider,
        }
    }
}

impl From<&AutoRigSpec> for BinaryAutoRigSpec {
    fn from(s: &AutoRigSpec) -> Self {
        Self {
            input_mesh: s.input_mesh.clone(),
            rig_preset: s.rig_preset.clone(),
            embed_animations: s.embed_animations.clone(),
            preferred_provider: s.preferred_provider.clone(),
        }
    }
}

impl From<BinaryAutoRigSpec> for AutoRigSpec {
    fn from(s: BinaryAutoRigSpec) -> Self {
        Self {
            input_mesh: s.input_mesh,
            rig_preset: s.rig_preset,
            embed_animations: s.embed_animations,
            preferred_provider: s.preferred_provider,
        }
    }
}

impl Serialize for AutoRigSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            HumanAutoRigSpec::from(self).serialize(serializer)
        } else {
            BinaryAutoRigSpec::from(self).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for AutoRigSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            HumanAutoRigSpec::deserialize(deserializer).map(Into::into)
        } else {
            BinaryAutoRigSpec::deserialize(deserializer).map(Into::into)
        }
    }
}

/// Validated auto-rigging execution provider preference (`3D-3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoRigProvider {
    Auto,
    Builtin,
    Blender,
}

impl AutoRigProvider {
    /// Parses a `preferred_provider` string (`"auto"`, `"builtin"`, `"blender"`).
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "builtin" => Ok(Self::Builtin),
            "blender" => Ok(Self::Blender),
            "" => Err(
                "AutoRig preferred_provider cannot be empty; valid providers are: auto, builtin, blender"
                    .to_string(),
            ),
            other => Err(format!(
                "Unsupported AutoRig preferred_provider '{other}'; valid providers are: auto, builtin, blender"
            )),
        }
    }
}

impl AutoRigSpec {
    /// Creates an auto-rig spec with the input mesh and specified rig preset.
    pub fn new(input_mesh: impl Into<Bytes>, rig_preset: impl Into<String>) -> Self {
        Self {
            input_mesh: input_mesh.into(),
            rig_preset: rig_preset.into(),
            embed_animations: default_embed_animations(),
            preferred_provider: None,
        }
    }

    /// Overrides the animation clips to embed in the output asset.
    pub fn with_animations(mut self, animations: Vec<String>) -> Self {
        self.embed_animations = animations;
        self
    }

    /// Sets the preferred auto-rigging provider ("auto", "builtin", "blender").
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.preferred_provider = Some(provider.into());
        self
    }

    /// Parses `preferred_provider`, defaulting `None` to [`AutoRigProvider::Builtin`].
    pub fn parse_provider(&self) -> Result<AutoRigProvider, String> {
        match self.preferred_provider.as_deref() {
            None => Ok(AutoRigProvider::Builtin),
            Some(p) => AutoRigProvider::parse(p),
        }
    }

    /// Validates a `rig_preset` value (`"biped"`, `"quadruped"`, `"generic"`).
    pub fn validate_rig_preset(preset: &str) -> Result<&'static str, String> {
        match preset.trim().to_ascii_lowercase().as_str() {
            "biped" => Ok("biped"),
            "quadruped" => Ok("quadruped"),
            "generic" => Ok("generic"),
            "" => Err("AutoRig rig_preset cannot be empty".to_string()),
            other => Err(format!(
                "Unsupported AutoRig rig_preset '{other}'; valid presets are: biped, quadruped, generic"
            )),
        }
    }

    /// Validates an `embed_animations` entry (`"idle"`, `"walk"`, `"turnaround"`).
    pub fn validate_animation_clip(clip: &str) -> Result<&'static str, String> {
        match clip.trim().to_ascii_lowercase().as_str() {
            "idle" => Ok("idle"),
            "walk" => Ok("walk"),
            "turnaround" => Ok("turnaround"),
            "" => Err(
                "AutoRig embed_animations entry cannot be empty; valid clips are: idle, walk, turnaround"
                    .to_string(),
            ),
            other => Err(format!(
                "Unsupported AutoRig animation clip '{other}'; valid clips are: idle, walk, turnaround"
            )),
        }
    }

    /// Validates a full `embed_animations` list, rejecting invalid or duplicate clips.
    pub fn validate_animation_clips(clips: &[String]) -> Result<Vec<&'static str>, String> {
        let mut seen = Vec::with_capacity(clips.len());
        for clip in clips {
            let norm = Self::validate_animation_clip(clip)?;
            if seen.contains(&norm) {
                return Err(format!(
                    "Duplicate AutoRig animation clip '{norm}' in embed_animations"
                ));
            }
            seen.push(norm);
        }
        Ok(seen)
    }
}

/// Concrete computation payload and execution specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskSpec {
    /// Direct command execution (e.g. `echo`, `python3`, CLI tools).
    Command {
        program: String,
        args: Vec<String>,
        env: HashMap<String, String>,
        working_dir: Option<PathBuf>,
        stdin: Option<Vec<u8>>,
    },
    /// Shell script execution via system shell.
    ShellScript {
        script: String,
        interpreter: Option<String>,
        env: HashMap<String, String>,
    },
    /// Distributed Rust compilation job.
    RustCompilation {
        crate_name: String,
        /// Relative file paths mapped to file contents (e.g., "Cargo.toml", "src/lib.rs").
        source_files: HashMap<String, String>,
        /// Flags passed to compiler / cargo (e.g., ["--crate-type", "lib"]).
        compiler_flags: Vec<String>,
        target_dir: Option<PathBuf>,
    },
    /// GPU compute workload (matrix multiplication, hash calculations, kernel execution).
    GpuCompute {
        kernel_name: String,
        input_data: Vec<u8>,
        work_group_size: u32,
        simulated_matrix_dim: u32,
    },
    /// In-memory built-in test task for rapid verification.
    BuiltinTest {
        test_name: String,
        iterations: u32,
        duration_ms: u64,
        should_fail: bool,
        require_gpu: bool,
    },
    /// Local on-device 3D mesh generation from text prompt or input image.
    Generative3D(Generative3DSpec),
    /// Local automated skeleton rigging and animation synthesis for a 3D mesh.
    AutoRig(AutoRigSpec),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
enum HumanTaskSpec {
    Command {
        #[serde(alias = "command")]
        program: String,
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
        #[serde(default)]
        working_dir: Option<PathBuf>,
        #[serde(default)]
        stdin: Option<Vec<u8>>,
    },
    ShellScript {
        script: String,
        #[serde(default)]
        interpreter: Option<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
    RustCompilation {
        crate_name: String,
        source_files: HashMap<String, String>,
        #[serde(default, alias = "cargo_args")]
        compiler_flags: Vec<String>,
        #[serde(default)]
        target_dir: Option<PathBuf>,
    },
    GpuCompute {
        kernel_name: String,
        #[serde(default)]
        input_data: Vec<u8>,
        #[serde(default = "default_work_group_size")]
        work_group_size: u32,
        #[serde(default = "default_matrix_dim")]
        simulated_matrix_dim: u32,
    },
    BuiltinTest {
        #[serde(default = "default_test_name")]
        test_name: String,
        #[serde(default = "default_iterations")]
        iterations: u32,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default)]
        should_fail: bool,
        #[serde(default)]
        require_gpu: bool,
    },
    #[serde(
        alias = "generative_3d",
        alias = "generative3d",
        alias = "3d",
        alias = "Generative3d"
    )]
    Generative3D(Generative3DSpec),
    #[serde(
        alias = "auto_rig",
        alias = "autorig",
        alias = "rig",
        alias = "Auto_Rig"
    )]
    AutoRig(AutoRigSpec),
}

#[derive(Serialize, Deserialize)]
enum BinaryTaskSpec {
    Command {
        program: String,
        args: Vec<String>,
        env: HashMap<String, String>,
        working_dir: Option<PathBuf>,
        #[serde(default)]
        stdin: Option<Vec<u8>>,
    },
    ShellScript {
        script: String,
        interpreter: Option<String>,
        env: HashMap<String, String>,
    },
    RustCompilation {
        crate_name: String,
        source_files: HashMap<String, String>,
        compiler_flags: Vec<String>,
        target_dir: Option<PathBuf>,
    },
    GpuCompute {
        kernel_name: String,
        #[serde(default)]
        input_data: Vec<u8>,
        work_group_size: u32,
        simulated_matrix_dim: u32,
    },
    BuiltinTest {
        test_name: String,
        iterations: u32,
        duration_ms: u64,
        should_fail: bool,
        require_gpu: bool,
    },
    Generative3D(Generative3DSpec),
    AutoRig(AutoRigSpec),
}

impl From<TaskSpec> for HumanTaskSpec {
    fn from(spec: TaskSpec) -> Self {
        match spec {
            TaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            } => HumanTaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            },
            TaskSpec::ShellScript {
                script,
                interpreter,
                env,
            } => HumanTaskSpec::ShellScript {
                script,
                interpreter,
                env,
            },
            TaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir,
            } => HumanTaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir,
            },
            TaskSpec::GpuCompute {
                kernel_name,
                input_data,
                work_group_size,
                simulated_matrix_dim,
            } => HumanTaskSpec::GpuCompute {
                kernel_name,
                input_data,
                work_group_size,
                simulated_matrix_dim,
            },
            TaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            } => HumanTaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            },
            TaskSpec::Generative3D(s) => HumanTaskSpec::Generative3D(s),
            TaskSpec::AutoRig(s) => HumanTaskSpec::AutoRig(s),
        }
    }
}

impl From<HumanTaskSpec> for TaskSpec {
    fn from(spec: HumanTaskSpec) -> Self {
        match spec {
            HumanTaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            } => TaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            },
            HumanTaskSpec::ShellScript {
                script,
                interpreter,
                env,
            } => TaskSpec::ShellScript {
                script,
                interpreter,
                env,
            },
            HumanTaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir,
            } => TaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir,
            },
            HumanTaskSpec::GpuCompute {
                kernel_name,
                input_data,
                work_group_size,
                simulated_matrix_dim,
            } => TaskSpec::GpuCompute {
                kernel_name,
                input_data,
                work_group_size,
                simulated_matrix_dim,
            },
            HumanTaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            } => TaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            },
            HumanTaskSpec::Generative3D(s) => TaskSpec::Generative3D(s),
            HumanTaskSpec::AutoRig(s) => TaskSpec::AutoRig(s),
        }
    }
}

impl From<TaskSpec> for BinaryTaskSpec {
    fn from(spec: TaskSpec) -> Self {
        match spec {
            TaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            } => BinaryTaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            },
            TaskSpec::ShellScript {
                script,
                interpreter,
                env,
            } => BinaryTaskSpec::ShellScript {
                script,
                interpreter,
                env,
            },
            TaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir,
            } => BinaryTaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir,
            },
            TaskSpec::GpuCompute {
                kernel_name,
                input_data,
                work_group_size,
                simulated_matrix_dim,
            } => BinaryTaskSpec::GpuCompute {
                kernel_name,
                input_data,
                work_group_size,
                simulated_matrix_dim,
            },
            TaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            } => BinaryTaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            },
            TaskSpec::Generative3D(s) => BinaryTaskSpec::Generative3D(s),
            TaskSpec::AutoRig(s) => BinaryTaskSpec::AutoRig(s),
        }
    }
}

impl From<BinaryTaskSpec> for TaskSpec {
    fn from(spec: BinaryTaskSpec) -> Self {
        match spec {
            BinaryTaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            } => TaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            },
            BinaryTaskSpec::ShellScript {
                script,
                interpreter,
                env,
            } => TaskSpec::ShellScript {
                script,
                interpreter,
                env,
            },
            BinaryTaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir,
            } => TaskSpec::RustCompilation {
                crate_name,
                source_files,
                compiler_flags,
                target_dir,
            },
            BinaryTaskSpec::GpuCompute {
                kernel_name,
                input_data,
                work_group_size,
                simulated_matrix_dim,
            } => TaskSpec::GpuCompute {
                kernel_name,
                input_data,
                work_group_size,
                simulated_matrix_dim,
            },
            BinaryTaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            } => TaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            },
            BinaryTaskSpec::Generative3D(s) => TaskSpec::Generative3D(s),
            BinaryTaskSpec::AutoRig(s) => TaskSpec::AutoRig(s),
        }
    }
}

impl Serialize for TaskSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            HumanTaskSpec::from(self.clone()).serialize(serializer)
        } else {
            BinaryTaskSpec::from(self.clone()).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for TaskSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            HumanTaskSpec::deserialize(deserializer).map(Into::into)
        } else {
            BinaryTaskSpec::deserialize(deserializer).map(Into::into)
        }
    }
}

impl TaskSpec {
    pub fn new_command(program: impl Into<String>, args: Vec<String>) -> Self {
        Self::Command {
            program: program.into(),
            args,
            env: HashMap::new(),
            working_dir: None,
            stdin: None,
        }
    }

    pub fn command(program: impl Into<String>, args: Vec<String>) -> Self {
        Self::new_command(program, args)
    }

    pub fn new_shell_script(script: impl Into<String>) -> Self {
        Self::ShellScript {
            script: script.into(),
            interpreter: None,
            env: HashMap::new(),
        }
    }

    pub fn shell_script(script: impl Into<String>) -> Self {
        Self::new_shell_script(script)
    }

    pub fn new_rust_compilation(
        crate_name: impl Into<String>,
        source_files: HashMap<String, String>,
        compiler_flags: Vec<String>,
    ) -> Self {
        Self::RustCompilation {
            crate_name: crate_name.into(),
            source_files,
            compiler_flags,
            target_dir: None,
        }
    }

    pub fn rust_compilation(
        crate_name: impl Into<String>,
        source_files: HashMap<String, String>,
        compiler_flags: Vec<String>,
    ) -> Self {
        Self::new_rust_compilation(crate_name, source_files, compiler_flags)
    }

    pub fn new_gpu_compute(kernel_name: impl Into<String>, simulated_matrix_dim: u32) -> Self {
        Self::GpuCompute {
            kernel_name: kernel_name.into(),
            input_data: Vec::new(),
            work_group_size: default_work_group_size(),
            simulated_matrix_dim,
        }
    }

    pub fn gpu_compute(kernel_name: impl Into<String>, simulated_matrix_dim: u32) -> Self {
        Self::new_gpu_compute(kernel_name, simulated_matrix_dim)
    }

    pub fn gpu_compute_with_params(
        kernel_name: impl Into<String>,
        input_data: Vec<u8>,
        work_group_size: u32,
        simulated_matrix_dim: u32,
    ) -> Self {
        Self::GpuCompute {
            kernel_name: kernel_name.into(),
            input_data,
            work_group_size,
            simulated_matrix_dim,
        }
    }

    pub fn new_builtin_test(test_name: impl Into<String>, iterations: u32) -> Self {
        Self::BuiltinTest {
            test_name: test_name.into(),
            iterations,
            duration_ms: 0,
            should_fail: false,
            require_gpu: false,
        }
    }

    pub fn builtin_test(test_name: impl Into<String>, iterations: u32) -> Self {
        Self::new_builtin_test(test_name, iterations)
    }

    /// Creates a new Generative3D task specification from a text prompt.
    pub fn new_generative_3d(prompt: impl Into<String>) -> Self {
        Self::Generative3D(Generative3DSpec::new_prompt(prompt))
    }

    /// Alias for new_generative_3d.
    pub fn generative_3d(prompt: impl Into<String>) -> Self {
        Self::new_generative_3d(prompt)
    }

    /// Creates a new Generative3D task specification from an input image buffer.
    pub fn new_generative_3d_image(image_data: impl Into<Bytes>) -> Self {
        Self::Generative3D(Generative3DSpec::new_image(image_data))
    }

    /// Creates a new AutoRig task specification from input mesh bytes and a rig preset.
    pub fn new_auto_rig(input_mesh: impl Into<Bytes>, rig_preset: impl Into<String>) -> Self {
        Self::AutoRig(AutoRigSpec::new(input_mesh, rig_preset))
    }

    /// Alias for new_auto_rig.
    pub fn auto_rig(input_mesh: impl Into<Bytes>, rig_preset: impl Into<String>) -> Self {
        Self::new_auto_rig(input_mesh, rig_preset)
    }

    /// Returns the static string descriptor of the task variant type.
    pub fn task_type(&self) -> &'static str {
        match self {
            TaskSpec::Command { .. } => "Command",
            TaskSpec::ShellScript { .. } => "ShellScript",
            TaskSpec::RustCompilation { .. } => "RustCompilation",
            TaskSpec::GpuCompute { .. } => "GpuCompute",
            TaskSpec::BuiltinTest { .. } => "BuiltinTest",
            TaskSpec::Generative3D(_) => "Generative3D",
            TaskSpec::AutoRig(_) => "AutoRig",
        }
    }

    /// Validates internal consistency of the task specification.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            TaskSpec::Command { program, .. } => {
                if program.trim().is_empty() {
                    return Err("Command program cannot be empty".to_string());
                }
            }
            TaskSpec::ShellScript { script, .. } => {
                if script.trim().is_empty() {
                    return Err("Shell script cannot be empty".to_string());
                }
            }
            TaskSpec::RustCompilation {
                crate_name,
                source_files,
                ..
            } => {
                if crate_name.trim().is_empty() {
                    return Err("Rust compilation crate_name cannot be empty".to_string());
                }
                if source_files.is_empty() {
                    return Err("Rust compilation requires at least one source file".to_string());
                }
            }
            TaskSpec::GpuCompute { kernel_name, .. } => {
                if kernel_name.trim().is_empty() {
                    return Err("GPU kernel_name cannot be empty".to_string());
                }
            }
            TaskSpec::BuiltinTest { .. } => {}
            TaskSpec::Generative3D(spec) => {
                let has_prompt = spec
                    .prompt
                    .as_ref()
                    .map(|p| !p.trim().is_empty())
                    .unwrap_or(false);
                let has_image = spec
                    .image_data
                    .as_ref()
                    .map(|img| !img.is_empty())
                    .unwrap_or(false);
                if !has_prompt && !has_image {
                    return Err(
                        "Generative3D requires at least a non-empty prompt or non-empty image_data"
                            .to_string(),
                    );
                }
                if spec.quality.trim().is_empty() {
                    return Err("Generative3D quality cannot be empty".to_string());
                }
                let engine = spec.try_engine()?;
                if engine == Engine3D::Trellis {
                    return Err(
                        "Trellis 3D neural engine is not supported; use sdf or triposr".to_string(),
                    );
                }
                if has_image {
                    match engine {
                        Engine3D::Auto => {
                            return Err(
                                "Image input is only supported with neural 3D engines (e.g. triposr); the auto engine does not accept images"
                                    .to_string(),
                            );
                        }
                        Engine3D::Sdf => {
                            return Err(
                                "Tier 0 procedural SDF engine does not support image input (text prompt only)"
                                    .to_string(),
                            );
                        }
                        Engine3D::TripoSr | Engine3D::Trellis => {}
                    }
                }
            }
            TaskSpec::AutoRig(spec) => {
                if spec.input_mesh.is_empty() {
                    return Err("AutoRig input_mesh cannot be empty".to_string());
                }
                AutoRigSpec::validate_rig_preset(&spec.rig_preset)?;
                AutoRigSpec::validate_animation_clips(&spec.embed_animations)?;
                spec.parse_provider()?;
            }
        }
        Ok(())
    }

    /// Returns true if this specification inherently requires GPU execution.
    pub fn requires_gpu(&self) -> bool {
        match self {
            TaskSpec::GpuCompute { .. } => true,
            TaskSpec::BuiltinTest { require_gpu, .. } => *require_gpu,
            TaskSpec::Generative3D(spec) => spec.engine().requires_gpu(),
            TaskSpec::AutoRig(_) => false,
            _ => false,
        }
    }
}

/// Incremental computational snapshot emitted by a Worker during execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointData {
    pub sequence: u64,
    pub delta_state: Bytes,
    pub timestamp: u64,
}

impl CheckpointData {
    /// Creates a new CheckpointData with sequence, delta state, and current UNIX epoch timestamp.
    pub fn new(sequence: u64, delta_state: impl Into<Bytes>) -> Self {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            sequence,
            delta_state: delta_state.into(),
            timestamp,
        }
    }
}

/// Maximum allowable size for a single staged input file (32 MiB).
pub const MAX_STAGED_FILE_BYTES: usize = 32 * 1024 * 1024;

/// Maximum allowable aggregate size for all staged input files in a task (32 MiB).
pub const MAX_AGGREGATE_STAGED_BYTES: usize = 32 * 1024 * 1024;

/// Maximum allowable size for a single output artifact captured from sandbox (10 MiB).
pub const MAX_OUTPUT_ARTIFACT_BYTES: usize = 10 * 1024 * 1024;

/// Maximum allowable aggregate size for all output artifacts captured in a task (32 MiB).
pub const MAX_AGGREGATE_ARTIFACT_BYTES: usize = 32 * 1024 * 1024;

/// Windows reserved DOS device names that cannot be created or accessed as files.
pub const WINDOWS_RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Computes SHA-256 digest over byte slice using ring.
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

/// Encodes byte slice into lowercase hexadecimal string without external dependencies.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// Validates and normalizes a relative sandbox path.
///
/// Enforces:
/// 1. Rejection of embedded null bytes (`\0`).
/// 2. Normalization of Windows backslashes `\` to canonical forward slashes `/`.
/// 3. Rejection of empty or root paths (`""`, `"/"`).
/// 4. Rejection of Unix absolute paths (`/etc/passwd`).
/// 5. Rejection of Windows drive letters (`C:\`, `C:foo.txt`).
/// 6. Rejection of Windows UNC paths (`\\server\share`).
/// 7. Rejection of parent directory traversal (`..`).
/// 8. Rejection of colons or alternate data streams (`:`).
/// 9. Rejection of Windows DOS reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`).
///
/// Returns the canonical forward-slash separated relative path.
pub fn validate_relative_sandbox_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("Path cannot be empty".to_string());
    }
    if raw.contains('\0') {
        return Err("Path contains prohibited null byte".to_string());
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(format!("Absolute paths are prohibited: '{raw}'"));
    }
    if raw.contains(':') {
        return Err(format!("Colons and drive letters are prohibited: '{raw}'"));
    }

    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err("Path cannot be empty".to_string());
    }
    if trimmed.starts_with('/') {
        return Err(format!("Absolute paths are prohibited: '{raw}'"));
    }
    if trimmed.starts_with("//") {
        return Err(format!("UNC prefix is prohibited: '{raw}'"));
    }

    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        let seg_trimmed = seg.trim();
        if seg_trimmed.is_empty() || seg_trimmed == "." {
            continue;
        }
        if seg_trimmed == ".." {
            return Err(format!(
                "Parent directory traversal ('..') is prohibited: '{raw}'"
            ));
        }
        let cleaned = seg_trimmed.trim_end_matches([' ', '.']);
        if cleaned.is_empty() {
            return Err(format!(
                "Illegal path component '{seg_trimmed}' consisting only of dots/spaces: '{raw}'"
            ));
        }
        let base_name = cleaned
            .split('.')
            .next()
            .unwrap_or(cleaned)
            .trim_end_matches([' ', '.'])
            .to_ascii_uppercase();
        if WINDOWS_RESERVED_DEVICE_NAMES.contains(&base_name.as_str()) {
            return Err(format!(
                "Windows reserved device name '{seg_trimmed}' is prohibited: '{raw}'"
            ));
        }
        segments.push(seg_trimmed);
    }

    if segments.is_empty() {
        return Err(format!(
            "Path resolved to empty after normalization: '{raw}'"
        ));
    }

    Ok(segments.join("/"))
}

/// Staged input file materialized into worker's task sandbox prior to execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedFile {
    /// Relative path within sandbox (canonical forward-slash delimited, e.g. "data/input.csv").
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 content digest.
    pub sha256: [u8; 32],
    /// Unix executable permission flag (0o755 if true, 0o644 if false).
    #[serde(default)]
    pub executable: bool,
    /// File payload bytes.
    pub data: Bytes,
}

impl StagedFile {
    pub fn new(path: impl Into<String>, data: impl Into<Bytes>, executable: bool) -> Self {
        let path = path.into();
        let data = data.into();
        let size = data.len() as u64;
        let sha256 = sha256_digest(data.as_bytes());
        Self {
            path,
            size,
            sha256,
            executable,
            data,
        }
    }

    pub fn verify_checksum(&self) -> bool {
        if self.data.len() as u64 != self.size {
            return false;
        }
        sha256_digest(self.data.as_bytes()) == self.sha256
    }

    pub fn sha256_hex(&self) -> String {
        hex_encode(&self.sha256)
    }
}

/// Output artifact collected from worker's task sandbox upon task completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputArtifact {
    /// Relative path within sandbox (e.g. "model/weights.bin").
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256 content digest.
    pub sha256: [u8; 32],
    /// File payload bytes.
    #[serde(alias = "content")]
    pub data: Bytes,
}

impl OutputArtifact {
    pub fn new(path: impl Into<String>, data: impl Into<Bytes>) -> Self {
        let path = path.into();
        let data = data.into();
        let size = data.len() as u64;
        let sha256 = sha256_digest(data.as_bytes());
        Self {
            path,
            size,
            sha256,
            data,
        }
    }

    pub fn verify_checksum(&self) -> bool {
        if self.data.len() as u64 != self.size {
            return false;
        }
        sha256_digest(self.data.as_bytes()) == self.sha256
    }

    pub fn sha256_hex(&self) -> String {
        hex_encode(&self.sha256)
    }

    #[inline]
    pub fn content(&self) -> &Bytes {
        &self.data
    }
}

/// The top-level task representation submitted to Master and dispatched to Workers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// Unique task ID.
    pub id: TaskId,
    /// Computation payload.
    pub spec: TaskSpec,
    /// Resource requirements and timeouts.
    pub requirements: TaskRequirements,
    /// UTC timestamp of creation (seconds since UNIX epoch).
    pub created_at_utc: u64,
    /// User-defined tags or labels.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Latest checkpoint data for delta resumption.
    #[serde(default)]
    pub latest_checkpoint: Option<CheckpointData>,
    /// Staged input files to be placed into the task sandbox prior to execution.
    #[serde(default)]
    pub staged_files: Vec<StagedFile>,
    /// Declared output artifact paths to be captured from sandbox upon completion.
    #[serde(default)]
    pub expected_outputs: Vec<String>,
    /// Content-addressed inputs (files and directory trees) the worker places into the sandbox
    /// before the run, fetching the blobs it lacks from the Master (see [`crate::blob`]).
    #[serde(default)]
    pub inputs: Vec<crate::blob::TaskInput>,
    /// Sandbox-relative patterns ([`crate::blob::OutputPattern`]) of files to bring back as
    /// blobs in `TaskResult::outputs`.
    #[serde(default)]
    pub output_globs: Vec<String>,
    /// The named, persistent workspace this task runs in (design 0039). Appended last: protocol
    /// version 6.
    #[serde(default)]
    pub workspace: Option<WorkspaceRef>,
    /// Optional fields of later features that the worker acts on (design 0082). Appended last:
    /// protocol version 10.
    #[serde(default)]
    pub extensions: Vec<Extension>,
}

mod action_cache;
pub use action_cache::*;
mod extension;
pub use extension::*;

/// Longest workspace name in bytes.
pub const MAX_WORKSPACE_NAME_BYTES: usize = 64;

/// Names that Windows treats as devices, in any case and with any extension (`nul.txt` is `nul`).
const WINDOWS_DEVICE_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Reference to a workspace: a directory on a worker that outlives the task (design 0039 D1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRef {
    /// The workspace name, see [`validate_workspace_name`].
    pub name: String,
    /// The tree to sync into the workspace before the run. `None` runs in the workspace as it is.
    pub source: Option<WorkspaceSource>,
}

/// What a workspace is synced from before a task runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceSource {
    /// A [`crate::blob::TreeManifest`] stored as blob `manifest`, `manifest_size` bytes long.
    Tree {
        manifest: crate::blob::BlobId,
        manifest_size: u64,
    },
}

/// The Master's remembered worker affinity for a named workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceAffinity {
    /// The workspace name.
    pub name: String,
    /// The worker that last ran or was scheduled for a task in this workspace.
    pub worker: Uuid,
    /// When the workspace was last scheduled or finished on `worker` (Unix seconds).
    pub last_used_utc: u64,
}

impl WorkspaceRef {
    /// A reference to workspace `name` that runs in it as it is.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            source: None,
        }
    }

    /// Builder method to sync the tree `manifest` into the workspace before the run.
    pub fn with_tree(mut self, manifest: crate::blob::BlobId, manifest_size: u64) -> Self {
        self.source = Some(WorkspaceSource::Tree {
            manifest,
            manifest_size,
        });
        self
    }

    /// Checks the name and the source.
    pub fn validate(&self) -> Result<(), String> {
        validate_workspace_name(&self.name)?;
        if let Some(WorkspaceSource::Tree { manifest_size, .. }) = &self.source {
            if *manifest_size == 0 || *manifest_size > crate::blob::MAX_MANIFEST_BYTES {
                return Err(format!(
                    "Workspace '{}' source manifest size {manifest_size} is outside 1..={} bytes",
                    self.name,
                    crate::blob::MAX_MANIFEST_BYTES
                ));
            }
        }
        Ok(())
    }
}

/// Validates a workspace name: 1 to 64 bytes of lowercase ASCII letters, digits, `.`, `_` and `-`;
/// it starts with a letter or a digit, does not end with `.`, and its part before the first `.` is
/// not a Windows device name. A valid name can never form a path, a device or two directories on a
/// case-insensitive file system.
pub fn validate_workspace_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_WORKSPACE_NAME_BYTES {
        return Err(format!(
            "Workspace name must be 1 to {MAX_WORKSPACE_NAME_BYTES} bytes, got {}",
            name.len()
        ));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-'))
    {
        return Err(format!(
            "Workspace name '{name}' contains {bad:?}; use lowercase ASCII letters, digits, '.', '_' and '-'"
        ));
    }
    if !name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit()) {
        return Err(format!(
            "Workspace name '{name}' must start with a letter or a digit"
        ));
    }
    if name.ends_with('.') {
        return Err(format!("Workspace name '{name}' must not end with '.'"));
    }
    let stem = name.split('.').next().unwrap_or(name);
    if WINDOWS_DEVICE_NAMES.contains(&stem) {
        return Err(format!(
            "Workspace name '{name}' starts with the Windows device name '{stem}'"
        ));
    }
    Ok(())
}

impl Task {
    /// Creates a new Task with generated TaskId and current timestamp.
    pub fn new(spec: TaskSpec, requirements: TaskRequirements) -> Self {
        let created_at_utc = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        Self {
            id: TaskId::new(),
            spec,
            requirements,
            created_at_utc,
            tags: Vec::new(),
            latest_checkpoint: None,
            staged_files: Vec::new(),
            expected_outputs: Vec::new(),
            inputs: Vec::new(),
            output_globs: Vec::new(),
            workspace: None,
            extensions: Vec::new(),
        }
    }

    /// Builder method to run the task in a persistent workspace.
    pub fn with_workspace(mut self, workspace: WorkspaceRef) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Builder method to attach tags.
    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    /// Builder method to attach latest checkpoint data.
    pub fn with_checkpoint(mut self, checkpoint: CheckpointData) -> Self {
        self.latest_checkpoint = Some(checkpoint);
        self
    }

    /// Builder method to attach staged input files.
    pub fn with_staged_files(mut self, staged_files: Vec<StagedFile>) -> Self {
        self.staged_files = staged_files;
        self
    }

    /// Builder method to attach a single staged input file.
    pub fn with_staged_file(mut self, file: StagedFile) -> Self {
        self.staged_files.push(file);
        self
    }

    /// Builder method to attach expected output artifact paths.
    pub fn with_expected_outputs(mut self, expected_outputs: Vec<String>) -> Self {
        self.expected_outputs = expected_outputs;
        self
    }

    /// Builder method to attach a single expected output artifact path.
    pub fn with_expected_output(mut self, path: impl Into<String>) -> Self {
        self.expected_outputs.push(path.into());
        self
    }

    /// Builder method to attach content-addressed inputs.
    pub fn with_inputs(mut self, inputs: Vec<crate::blob::TaskInput>) -> Self {
        self.inputs = inputs;
        self
    }

    /// Builder method to attach one content-addressed input.
    pub fn with_input(mut self, input: crate::blob::TaskInput) -> Self {
        self.inputs.push(input);
        self
    }

    /// Builder method to attach output file patterns.
    pub fn with_output_globs(mut self, patterns: Vec<String>) -> Self {
        self.output_globs = patterns;
        self
    }

    /// Builder method to attach one output file pattern.
    pub fn with_output_glob(mut self, pattern: impl Into<String>) -> Self {
        self.output_globs.push(pattern.into());
        self
    }

    /// True when the task moves files through the blob store (inputs or output patterns).
    pub fn uses_blobs(&self) -> bool {
        !self.inputs.is_empty() || !self.output_globs.is_empty()
    }

    /// True when the task carries `opt:repeatable` for speculative straggler re-run (`0060` D3).
    pub fn is_repeatable(&self) -> bool {
        crate::placement::is_repeatable_tags(&self.tags)
    }

    /// Mutates the task to record an updated checkpoint snapshot.
    pub fn update_checkpoint(&mut self, checkpoint: CheckpointData) {
        self.latest_checkpoint = Some(checkpoint);
    }

    /// Validates the task and checks for specification/requirement mismatches.
    pub fn validate(&self) -> Result<(), String> {
        self.spec.validate()?;
        self.requirements.validate()?;

        if self.spec.requires_gpu() && !self.requirements.requires_gpu_or_vram() {
            return Err(
                "TaskSpec requires GPU, but TaskRequirements.gpu_required is false".to_string(),
            );
        }

        self.placement()?;
        crate::placement::validate_task_user_tags(&self.tags)?;
        self.validate_extensions("master")?;

        let mut total_staged: u64 = 0;
        for file in &self.staged_files {
            if file.data.len() as u64 != file.size {
                return Err(format!(
                    "Staged file '{}' payload length {} does not match declared size {}",
                    file.path,
                    file.data.len(),
                    file.size
                ));
            }
            if file.size > MAX_STAGED_FILE_BYTES as u64 {
                return Err(format!(
                    "Staged file '{}' size {} exceeds single file limit of 32 MiB",
                    file.path, file.size
                ));
            }
            total_staged = total_staged.saturating_add(file.size);
            if total_staged > MAX_AGGREGATE_STAGED_BYTES as u64 {
                return Err("Aggregate staged files size exceeds limit of 32 MiB".to_string());
            }
            validate_relative_sandbox_path(&file.path)?;
        }

        for output in &self.expected_outputs {
            validate_relative_sandbox_path(output)?;
        }

        if self.uses_blobs() {
            // Only the workloads that run in a sandbox the task controls can use files.
            if !matches!(
                self.spec,
                TaskSpec::Command { .. }
                    | TaskSpec::ShellScript { .. }
                    | TaskSpec::RustCompilation { .. }
            ) {
                return Err(format!(
                    "Input and output files are supported for Command, ShellScript and \
                     RustCompilation tasks, not {}",
                    self.spec.task_type()
                ));
            }
            crate::blob::validate_task_inputs(&self.inputs)?;
            crate::blob::validate_output_patterns(&self.output_globs)?;
        }

        if let Some(workspace) = &self.workspace {
            workspace.validate()?;
            if !matches!(
                self.spec,
                TaskSpec::Command { .. } | TaskSpec::ShellScript { .. }
            ) {
                return Err(format!(
                    "Workspace tasks support Command and ShellScript tasks, not {}",
                    self.spec.task_type()
                ));
            }
            if !self.inputs.is_empty() || !self.staged_files.is_empty() {
                return Err(
                    "A workspace task cannot also carry inputs or staged files; sync the files into the workspace instead"
                        .to_string(),
                );
            }
        }

        if self.is_action_cache_enabled() {
            if !self.has_declared_cache_inputs() {
                return Err(
                    "action cache (--cache) requires at least one declared input (--input, --stage-file, or a synced workspace source)"
                        .to_string(),
                );
            }
            if self
                .workspace
                .as_ref()
                .is_some_and(|ws| ws.source.is_none())
            {
                return Err(
                    "action cache (--cache) cannot be used with an unsynced persistent workspace"
                        .to_string(),
                );
            }
        }

        Ok(())
    }

    /// The placement constraints in this task's `require:` tags (see [`crate::placement`]).
    pub fn placement(&self) -> Result<crate::placement::Placement, String> {
        crate::placement::Placement::from_task_tags(&self.tags)
    }

    /// Builder method to add placement constraints to the task's tags.
    pub fn with_placement(mut self, placement: &crate::placement::Placement) -> Self {
        self.tags.extend(placement.to_task_tags());
        self
    }
}

/// Execution outcome returned by a Worker upon task completion or termination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskResult {
    /// Worker UUID that executed the task.
    pub worker_id: Uuid,
    /// Task ID that was executed.
    pub task_id: TaskId,
    /// Process exit code (0 indicates success).
    pub exit_code: i32,
    /// Captured standard output.
    pub stdout: Bytes,
    /// Captured standard error.
    pub stderr: Bytes,
    /// Execution duration in milliseconds.
    pub execution_time_ms: u64,
    /// Whether the task was executed on a physical or simulated GPU.
    pub is_gpu_executed: bool,
    /// Hardware device name or compute engine descriptor (Requirement R4).
    pub device_name: Option<String>,
    /// Optional error message if execution or sandboxing encountered an error.
    pub error: Option<String>,
    /// Optional zero-copy binary asset payload (e.g. glTF 2.0 .glb model).
    pub asset_bytes: Option<Bytes>,
    /// Captured output artifacts extracted from sandbox.
    pub artifacts: Vec<OutputArtifact>,
    /// Files matched by `Task::output_globs` (and a `RustCompilation`'s artifacts), as blobs the
    /// worker uploaded to the Master's blob store (see [`crate::blob`]).
    pub outputs: Vec<crate::blob::BlobFile>,
    /// Whether this result was served from the Master's action cache (design 0100, protocol 12).
    pub cached: bool,
}

#[derive(Serialize, Deserialize)]
struct HumanTaskResult {
    pub worker_id: Uuid,
    pub task_id: TaskId,
    pub exit_code: i32,
    #[serde(with = "bytes_serde")]
    pub stdout: Bytes,
    #[serde(with = "bytes_serde")]
    pub stderr: Bytes,
    pub execution_time_ms: u64,
    pub is_gpu_executed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(
        default,
        with = "opt_bytes_serde",
        skip_serializing_if = "Option::is_none"
    )]
    pub asset_bytes: Option<Bytes>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<OutputArtifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<crate::blob::BlobFile>,
    #[serde(default)]
    pub cached: bool,
}

#[derive(Serialize, Deserialize)]
struct BinaryTaskResult {
    pub worker_id: Uuid,
    pub task_id: TaskId,
    pub exit_code: i32,
    #[serde(with = "bytes_serde")]
    pub stdout: Bytes,
    #[serde(with = "bytes_serde")]
    pub stderr: Bytes,
    pub execution_time_ms: u64,
    pub is_gpu_executed: bool,
    pub device_name: Option<String>,
    pub error: Option<String>,
    #[serde(default, with = "opt_bytes_serde")]
    pub asset_bytes: Option<Bytes>,
    #[serde(default)]
    pub artifacts: Vec<OutputArtifact>,
    #[serde(default)]
    pub outputs: Vec<crate::blob::BlobFile>,
    #[serde(default)]
    pub cached: bool,
}

/// Protocol v10/v11 bincode layout of [`TaskResult`] (ends at `outputs`, before `cached` in v12).
#[derive(Serialize, Deserialize)]
pub(crate) struct LegacyV10BinaryTaskResult {
    pub worker_id: Uuid,
    pub task_id: TaskId,
    pub exit_code: i32,
    #[serde(with = "bytes_serde")]
    pub stdout: Bytes,
    #[serde(with = "bytes_serde")]
    pub stderr: Bytes,
    pub execution_time_ms: u64,
    pub is_gpu_executed: bool,
    pub device_name: Option<String>,
    pub error: Option<String>,
    #[serde(default, with = "opt_bytes_serde")]
    pub asset_bytes: Option<Bytes>,
    #[serde(default)]
    pub artifacts: Vec<OutputArtifact>,
    #[serde(default)]
    pub outputs: Vec<crate::blob::BlobFile>,
}

/// Protocol v10/v11 JSON layout of [`TaskResult`] (omits `cached`).
/// Name starts with `Human` per `skip_serializing_if_is_kept_off_bincode_types` in `crates/core/src/lib.rs`.
#[derive(Serialize, Deserialize)]
pub(crate) struct HumanLegacyV10TaskResult {
    pub worker_id: Uuid,
    pub task_id: TaskId,
    pub exit_code: i32,
    #[serde(with = "bytes_serde")]
    pub stdout: Bytes,
    #[serde(with = "bytes_serde")]
    pub stderr: Bytes,
    pub execution_time_ms: u64,
    pub is_gpu_executed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(
        default,
        with = "opt_bytes_serde",
        skip_serializing_if = "Option::is_none"
    )]
    pub asset_bytes: Option<Bytes>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<OutputArtifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<crate::blob::BlobFile>,
}

#[derive(Serialize, Deserialize)]
struct LegacyBinaryTaskResult {
    pub worker_id: Uuid,
    pub task_id: TaskId,
    pub exit_code: i32,
    #[serde(with = "bytes_serde")]
    pub stdout: Bytes,
    #[serde(with = "bytes_serde")]
    pub stderr: Bytes,
    pub execution_time_ms: u64,
    pub is_gpu_executed: bool,
    pub device_name: Option<String>,
    pub error: Option<String>,
}

impl From<LegacyBinaryTaskResult> for TaskResult {
    fn from(l: LegacyBinaryTaskResult) -> Self {
        Self {
            worker_id: l.worker_id,
            task_id: l.task_id,
            exit_code: l.exit_code,
            stdout: l.stdout,
            stderr: l.stderr,
            execution_time_ms: l.execution_time_ms,
            is_gpu_executed: l.is_gpu_executed,
            device_name: l.device_name,
            error: l.error,
            asset_bytes: None,
            artifacts: Vec::new(),
            outputs: Vec::new(),
            cached: false,
        }
    }
}

impl From<&TaskResult> for LegacyV10BinaryTaskResult {
    fn from(r: &TaskResult) -> Self {
        Self {
            worker_id: r.worker_id,
            task_id: r.task_id,
            exit_code: r.exit_code,
            stdout: r.stdout.clone(),
            stderr: r.stderr.clone(),
            execution_time_ms: r.execution_time_ms,
            is_gpu_executed: r.is_gpu_executed,
            device_name: r.device_name.clone(),
            error: r.error.clone(),
            asset_bytes: r.asset_bytes.clone(),
            artifacts: r.artifacts.clone(),
            outputs: r.outputs.clone(),
        }
    }
}

impl From<LegacyV10BinaryTaskResult> for TaskResult {
    fn from(v: LegacyV10BinaryTaskResult) -> Self {
        Self {
            worker_id: v.worker_id,
            task_id: v.task_id,
            exit_code: v.exit_code,
            stdout: v.stdout,
            stderr: v.stderr,
            execution_time_ms: v.execution_time_ms,
            is_gpu_executed: v.is_gpu_executed,
            device_name: v.device_name,
            error: v.error,
            asset_bytes: v.asset_bytes,
            artifacts: v.artifacts,
            outputs: v.outputs,
            cached: false,
        }
    }
}

impl From<&TaskResult> for HumanLegacyV10TaskResult {
    fn from(r: &TaskResult) -> Self {
        Self {
            worker_id: r.worker_id,
            task_id: r.task_id,
            exit_code: r.exit_code,
            stdout: r.stdout.clone(),
            stderr: r.stderr.clone(),
            execution_time_ms: r.execution_time_ms,
            is_gpu_executed: r.is_gpu_executed,
            device_name: r.device_name.clone(),
            error: r.error.clone(),
            asset_bytes: r.asset_bytes.clone(),
            artifacts: r.artifacts.clone(),
            outputs: r.outputs.clone(),
        }
    }
}

impl From<HumanLegacyV10TaskResult> for TaskResult {
    fn from(v: HumanLegacyV10TaskResult) -> Self {
        Self {
            worker_id: v.worker_id,
            task_id: v.task_id,
            exit_code: v.exit_code,
            stdout: v.stdout,
            stderr: v.stderr,
            execution_time_ms: v.execution_time_ms,
            is_gpu_executed: v.is_gpu_executed,
            device_name: v.device_name,
            error: v.error,
            asset_bytes: v.asset_bytes,
            artifacts: v.artifacts,
            outputs: v.outputs,
            cached: false,
        }
    }
}

impl From<&TaskResult> for HumanTaskResult {
    fn from(r: &TaskResult) -> Self {
        Self {
            worker_id: r.worker_id,
            task_id: r.task_id,
            exit_code: r.exit_code,
            stdout: r.stdout.clone(),
            stderr: r.stderr.clone(),
            execution_time_ms: r.execution_time_ms,
            is_gpu_executed: r.is_gpu_executed,
            device_name: r.device_name.clone(),
            error: r.error.clone(),
            asset_bytes: r.asset_bytes.clone(),
            artifacts: r.artifacts.clone(),
            outputs: r.outputs.clone(),
            cached: r.cached,
        }
    }
}

impl From<HumanTaskResult> for TaskResult {
    fn from(h: HumanTaskResult) -> Self {
        Self {
            worker_id: h.worker_id,
            task_id: h.task_id,
            exit_code: h.exit_code,
            stdout: h.stdout,
            stderr: h.stderr,
            execution_time_ms: h.execution_time_ms,
            is_gpu_executed: h.is_gpu_executed,
            device_name: h.device_name,
            error: h.error,
            asset_bytes: h.asset_bytes,
            artifacts: h.artifacts,
            outputs: h.outputs,
            cached: h.cached,
        }
    }
}

impl From<&TaskResult> for BinaryTaskResult {
    fn from(r: &TaskResult) -> Self {
        Self {
            worker_id: r.worker_id,
            task_id: r.task_id,
            exit_code: r.exit_code,
            stdout: r.stdout.clone(),
            stderr: r.stderr.clone(),
            execution_time_ms: r.execution_time_ms,
            is_gpu_executed: r.is_gpu_executed,
            device_name: r.device_name.clone(),
            error: r.error.clone(),
            asset_bytes: r.asset_bytes.clone(),
            artifacts: r.artifacts.clone(),
            outputs: r.outputs.clone(),
            cached: r.cached,
        }
    }
}

impl From<BinaryTaskResult> for TaskResult {
    fn from(b: BinaryTaskResult) -> Self {
        Self {
            worker_id: b.worker_id,
            task_id: b.task_id,
            exit_code: b.exit_code,
            stdout: b.stdout,
            stderr: b.stderr,
            execution_time_ms: b.execution_time_ms,
            is_gpu_executed: b.is_gpu_executed,
            device_name: b.device_name,
            error: b.error,
            asset_bytes: b.asset_bytes,
            artifacts: b.artifacts,
            outputs: b.outputs,
            cached: b.cached,
        }
    }
}

impl Serialize for TaskResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            HumanTaskResult::from(self).serialize(serializer)
        } else {
            BinaryTaskResult::from(self).serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for TaskResult {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            HumanTaskResult::deserialize(deserializer).map(Into::into)
        } else {
            BinaryTaskResult::deserialize(deserializer).map(Into::into)
        }
    }
}

impl TaskResult {
    /// Returns true if execution completed with zero exit code and no framework error.
    #[inline]
    pub fn is_success(&self) -> bool {
        self.exit_code == 0 && self.error.is_none()
    }

    /// Sets the hardware device name or compute engine descriptor.
    pub fn with_device_name(mut self, device_name: impl Into<String>) -> Self {
        self.device_name = Some(device_name.into());
        self
    }

    /// Attaches an asset binary payload (e.g. generated .glb file) to the result.
    pub fn with_asset_bytes(mut self, asset_bytes: impl Into<Bytes>) -> Self {
        self.asset_bytes = Some(asset_bytes.into());
        self
    }

    /// Sets or clears the asset binary payload.
    pub fn set_asset_bytes(&mut self, asset_bytes: Option<Bytes>) {
        self.asset_bytes = asset_bytes;
    }

    /// Returns a reference to the asset binary payload if present.
    pub fn asset_bytes(&self) -> Option<&Bytes> {
        self.asset_bytes.as_ref()
    }

    /// Returns stdout rendered as a string slice (lossy UTF-8 conversion if necessary).
    #[inline]
    pub fn stdout_str(&self) -> std::borrow::Cow<'_, str> {
        self.stdout.to_string_lossy()
    }

    /// Returns stderr rendered as a string slice (lossy UTF-8 conversion if necessary).
    #[inline]
    pub fn stderr_str(&self) -> std::borrow::Cow<'_, str> {
        self.stderr.to_string_lossy()
    }

    /// Convenience constructor for successful execution.
    pub fn success(
        worker_id: Uuid,
        task_id: TaskId,
        stdout: impl Into<Bytes>,
        execution_time_ms: u64,
        is_gpu_executed: bool,
    ) -> Self {
        Self {
            worker_id,
            task_id,
            exit_code: 0,
            stdout: stdout.into(),
            stderr: Bytes::new(),
            execution_time_ms,
            is_gpu_executed,
            device_name: None,
            error: None,
            asset_bytes: None,
            artifacts: Vec::new(),
            outputs: Vec::new(),
            cached: false,
        }
    }

    /// Convenience constructor for failed execution.
    pub fn failure(
        worker_id: Uuid,
        task_id: TaskId,
        exit_code: i32,
        stdout: impl Into<Bytes>,
        stderr: impl Into<Bytes>,
        execution_time_ms: u64,
        error: Option<String>,
    ) -> Self {
        Self {
            worker_id,
            task_id,
            exit_code,
            stdout: stdout.into(),
            stderr: stderr.into(),
            execution_time_ms,
            is_gpu_executed: false,
            device_name: None,
            error,
            asset_bytes: None,
            artifacts: Vec::new(),
            outputs: Vec::new(),
            cached: false,
        }
    }

    /// Builder method to attach captured output artifacts.
    pub fn with_artifacts(mut self, artifacts: Vec<OutputArtifact>) -> Self {
        self.artifacts = artifacts;
        self
    }

    /// Builder method to attach a single output artifact.
    pub fn with_artifact(mut self, artifact: OutputArtifact) -> Self {
        self.artifacts.push(artifact);
        self
    }

    /// Builder method to attach output files held as blobs.
    pub fn with_outputs(mut self, outputs: Vec<crate::blob::BlobFile>) -> Self {
        self.outputs = outputs;
        self
    }

    /// Builder method to mark whether this result came from the action cache.
    pub fn with_cached(mut self, cached: bool) -> Self {
        self.cached = cached;
        self
    }

    /// Deserializes a `TaskResult` from bincode bytes with v10 and legacy binary schema fallback.
    pub fn from_bincode_bytes(bytes: &[u8]) -> Result<Self, bincode::Error> {
        match bincode::deserialize::<BinaryTaskResult>(bytes) {
            Ok(b) => Ok(b.into()),
            Err(_) => match bincode::deserialize::<LegacyV10BinaryTaskResult>(bytes) {
                Ok(v10) => Ok(v10.into()),
                Err(_) => {
                    let legacy: LegacyBinaryTaskResult = bincode::deserialize(bytes)?;
                    Ok(legacy.into())
                }
            },
        }
    }
}

/// Finite State Machine representation of a task's lifecycle on the Master.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskStatus {
    /// Submitted to Master and waiting in queue for available eligible worker.
    Queued,
    /// Selected by scheduler and dispatched to a worker.
    Assigned,
    /// Worker has acknowledged receipt and started execution.
    Running,
    /// Successfully finished execution (exit code 0).
    Completed,
    /// Execution failed (non-zero exit code or process error).
    Failed,
    /// Failed or orphaned by worker disconnect; re-queued for retry.
    Retried,
    /// Execution exceeded timeout threshold and was cancelled.
    TimedOut,
    /// Explicitly cancelled by user or client RPC.
    Cancelled,
}

impl TaskStatus {
    /// Returns true if this state is terminal (no further transitions possible).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TaskStatus::Completed
                | TaskStatus::Failed
                | TaskStatus::TimedOut
                | TaskStatus::Cancelled
        )
    }

    /// Returns true if the task is actively assigned or running on a worker.
    pub fn is_active(&self) -> bool {
        matches!(self, TaskStatus::Assigned | TaskStatus::Running)
    }

    /// Enforces the valid state transitions of the Master FSM.
    pub fn can_transition_to(&self, next: TaskStatus) -> bool {
        match self {
            TaskStatus::Queued => matches!(next, TaskStatus::Assigned | TaskStatus::Cancelled),
            TaskStatus::Assigned => matches!(
                next,
                TaskStatus::Running
                    | TaskStatus::Queued
                    | TaskStatus::Retried
                    | TaskStatus::Failed
                    | TaskStatus::TimedOut
                    | TaskStatus::Cancelled
            ),
            TaskStatus::Running => matches!(
                next,
                TaskStatus::Completed
                    | TaskStatus::Failed
                    | TaskStatus::Retried
                    | TaskStatus::TimedOut
                    | TaskStatus::Cancelled
            ),
            TaskStatus::Retried => matches!(next, TaskStatus::Queued | TaskStatus::Failed),
            // Terminal states cannot transition to anything
            TaskStatus::Completed
            | TaskStatus::Failed
            | TaskStatus::TimedOut
            | TaskStatus::Cancelled => false,
        }
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

// LV-4: cfg(windows) Windows console API probe in tests (production code in task.rs stays denied).
#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// cp437/cp850 "dir" output with an accented byte (0x82 = e-acute), invalid as UTF-8.
    fn oem_output() -> Vec<u8> {
        let mut v = b"Volume in drive C is Syst".to_vec();
        v.push(0x82);
        v.extend_from_slice(b"me\r\n 12 File(s)\r\n");
        v
    }

    #[test]
    fn test_bytes_valid_utf8_views_are_whole_and_borrowed() {
        let b = Bytes::from("h\u{e9}llo w\u{f6}rld \u{1f980}");
        assert_eq!(b.as_str(), "h\u{e9}llo w\u{f6}rld \u{1f980}");
        assert_eq!(b.try_as_str(), Some("h\u{e9}llo w\u{f6}rld \u{1f980}"));
        assert!(matches!(b.to_string_lossy(), std::borrow::Cow::Borrowed(_)));
        assert_eq!(b.to_string(), "h\u{e9}llo w\u{f6}rld \u{1f980}");
        assert_eq!(Bytes::new().as_str(), "");
        assert_eq!(Bytes::new().try_as_str(), Some(""));
    }

    #[test]
    fn test_bytes_non_utf8_output_is_not_blanked() {
        let raw = oem_output();
        let b = Bytes::from(raw.clone());

        // The lossy accessor keeps everything, marking only the bad byte.
        let lossy = b.to_string_lossy();
        assert!(matches!(lossy, std::borrow::Cow::Owned(_)));
        assert!(lossy.contains("Volume in drive C is Syst\u{fffd}me"));
        assert!(lossy.contains("12 File(s)"));
        assert_eq!(
            b.to_string(),
            lossy,
            "Display must not blank invalid output either"
        );

        // The borrowed view keeps the valid prefix instead of discarding the buffer.
        assert_eq!(b.as_str(), "Volume in drive C is Syst");
        assert_eq!(b.try_as_str(), None);
        // The raw bytes are untouched.
        assert_eq!(b.as_bytes(), raw.as_slice());
    }

    #[test]
    fn test_bytes_truncated_multibyte_char_keeps_everything_before_it() {
        // A byte cap that lands inside a 4-byte character (the runner truncates at a byte limit).
        let mut raw = b"first line\nsecond line\n".to_vec();
        raw.extend_from_slice(&"\u{1f980}".as_bytes()[..2]);
        let b = Bytes::from(raw);
        assert_eq!(b.as_str(), "first line\nsecond line\n");
        assert_eq!(b.to_string_lossy(), "first line\nsecond line\n\u{fffd}");
        assert_eq!(b.try_as_str(), None);

        // Invalid first byte: borrowed view is empty, lossy view is not.
        let b = Bytes::from(vec![0xFF, 0xFE, b'o', b'k']);
        assert_eq!(b.as_str(), "");
        assert_eq!(b.to_string_lossy(), "\u{fffd}\u{fffd}ok");
    }

    #[test]
    fn test_bytes_string_equality_is_byte_exact() {
        let invalid = Bytes::from(vec![0xFF, 0xFE]);
        // Invalid UTF-8 used to compare equal to "" because as_str() blanked it.
        let (empty_str, empty_string) = ("", String::new());
        assert!(invalid != empty_str);
        assert!(invalid != *empty_str);
        assert!(invalid != empty_string);
        assert!(empty_str != invalid);
        assert!(empty_string != invalid);

        let partly = Bytes::from(b"abc\xFFdef".to_vec());
        assert!(
            partly != "abc",
            "prefix view must not make a different buffer equal"
        );
        assert!(partly != "abcdef");

        let ok = Bytes::from("same");
        let owned = String::from("same");
        assert!(ok == "same" && ok == *"same" && ok == owned);
        assert!("same" == ok && owned == ok);
        assert!(ok != "other");
    }

    #[test]
    fn test_task_result_stdout_str_uses_lossy_accessor_for_non_utf8() {
        let mut result = TaskResult::success(
            Uuid::new_v4(),
            TaskId::new(),
            Bytes::from(oem_output()),
            1,
            false,
        );
        result.stderr = Bytes::from(vec![b'e', 0x80, b'r']);
        assert!(result.stdout_str().contains("Syst\u{fffd}me"));
        assert!(result.stdout_str().contains("12 File(s)"));
        assert_eq!(result.stderr_str(), "e\u{fffd}r");

        // Valid output is still borrowed, not copied.
        let ok = TaskResult::success(Uuid::new_v4(), TaskId::new(), Bytes::from("fine"), 1, false);
        assert!(matches!(
            ok.stdout_str(),
            std::borrow::Cow::Borrowed("fine")
        ));
    }

    #[test]
    fn test_bytes_non_utf8_survives_both_wire_codecs() {
        let b = Bytes::from(oem_output());
        let bin: Bytes = bincode::deserialize(&bincode::serialize(&b).unwrap()).unwrap();
        assert_eq!(bin.as_bytes(), b.as_bytes());
        let json: Bytes = serde_json::from_slice(&serde_json::to_vec(&b).unwrap()).unwrap();
        assert_eq!(json.as_bytes(), b.as_bytes());
    }

    #[test]
    fn test_task_id_serde_transparent() {
        let raw_uuid = Uuid::new_v4();
        let task_id = TaskId::from_uuid(raw_uuid);

        let json = serde_json::to_string(&task_id).unwrap();
        // Because of #[serde(transparent)], it should be serialized directly as a quoted UUID string
        assert_eq!(json, format!("\"{}\"", raw_uuid));

        let deserialized: TaskId = serde_json::from_str(&json).unwrap();
        assert_eq!(task_id, deserialized);
        assert_eq!(task_id.to_string(), raw_uuid.to_string());
    }

    #[test]
    fn test_task_spec_validation() {
        // 1. Empty command
        let invalid_cmd = TaskSpec::Command {
            program: "".into(),
            args: vec![],
            env: HashMap::new(),
            working_dir: None,
            stdin: None,
        };
        assert!(invalid_cmd.validate().is_err());

        // 2. Valid command
        let valid_cmd = TaskSpec::Command {
            program: "ls".into(),
            args: vec!["-la".into()],
            env: HashMap::new(),
            working_dir: None,
            stdin: None,
        };
        assert!(valid_cmd.validate().is_ok());

        // 3. Empty Rust compilation crate name
        let invalid_rust = TaskSpec::RustCompilation {
            crate_name: "".into(),
            source_files: HashMap::new(),
            compiler_flags: vec![],
            target_dir: None,
        };
        assert!(invalid_rust.validate().is_err());

        // 4. Rust compilation without source files
        let no_sources_rust = TaskSpec::RustCompilation {
            crate_name: "my_crate".into(),
            source_files: HashMap::new(),
            compiler_flags: vec![],
            target_dir: None,
        };
        assert!(no_sources_rust.validate().is_err());

        // 5. Valid Rust compilation
        let mut sources = HashMap::new();
        sources.insert("Cargo.toml".into(), "[package]\nname = \"foo\"".into());
        let valid_rust = TaskSpec::RustCompilation {
            crate_name: "my_crate".into(),
            source_files: sources,
            compiler_flags: vec!["--release".into()],
            target_dir: None,
        };
        assert!(valid_rust.validate().is_ok());
    }

    #[test]
    fn test_task_gpu_mismatch_validation() {
        // Spec requires GPU, but requirements state gpu_required = false
        let gpu_spec = TaskSpec::GpuCompute {
            kernel_name: "matrix_mult".into(),
            input_data: vec![1, 2, 3],
            work_group_size: 16,
            simulated_matrix_dim: 64,
        };
        let bad_requirements = TaskRequirements::generic(1, 60);

        let task = Task::new(gpu_spec.clone(), bad_requirements);
        assert!(
            task.validate().is_err(),
            "Should error when GPU spec lacks gpu_required"
        );

        let good_requirements = TaskRequirements::gpu(60);
        let valid_task = Task::new(gpu_spec, good_requirements);
        assert!(valid_task.validate().is_ok());
    }

    #[test]
    fn test_task_spec_serde_aliases_and_defaults() {
        // Test "command" alias deserializes into `program`
        let json_cmd = r#"{"type":"Command","command":"echo","args":["hi"]}"#;
        let spec: TaskSpec = serde_json::from_str(json_cmd).unwrap();
        match spec {
            TaskSpec::Command {
                program,
                args,
                env,
                working_dir,
                stdin,
            } => {
                assert_eq!(program, "echo");
                assert_eq!(args, vec!["hi"]);
                assert!(env.is_empty());
                assert!(working_dir.is_none());
                assert!(stdin.is_none());
            }
            _ => panic!("Expected Command variant"),
        }

        // Test "cargo_args" alias deserializes into `compiler_flags`
        let json_rust = r#"{"type":"RustCompilation","crate_name":"foo","source_files":{"src/lib.rs":"fn f(){}"},"cargo_args":["--release"]}"#;
        let spec_rust: TaskSpec = serde_json::from_str(json_rust).unwrap();
        match spec_rust {
            TaskSpec::RustCompilation {
                crate_name,
                compiler_flags,
                target_dir,
                ..
            } => {
                assert_eq!(crate_name, "foo");
                assert_eq!(compiler_flags, vec!["--release"]);
                assert!(target_dir.is_none());
            }
            _ => panic!("Expected RustCompilation variant"),
        }

        // Test GpuCompute defaults
        let json_gpu = r#"{"type":"GpuCompute","kernel_name":"test"}"#;
        let spec_gpu: TaskSpec = serde_json::from_str(json_gpu).unwrap();
        match spec_gpu {
            TaskSpec::GpuCompute {
                kernel_name,
                work_group_size,
                simulated_matrix_dim,
                ..
            } => {
                assert_eq!(kernel_name, "test");
                assert_eq!(work_group_size, 16);
                assert_eq!(simulated_matrix_dim, 64);
            }
            _ => panic!("Expected GpuCompute variant"),
        }

        // Test BuiltinTest defaults
        let json_builtin = r#"{"type":"BuiltinTest"}"#;
        let spec_builtin: TaskSpec = serde_json::from_str(json_builtin).unwrap();
        match spec_builtin {
            TaskSpec::BuiltinTest {
                test_name,
                iterations,
                duration_ms,
                should_fail,
                require_gpu,
            } => {
                assert_eq!(test_name, "hash_compute");
                assert_eq!(iterations, 100_000);
                assert_eq!(duration_ms, 0);
                assert!(!should_fail);
                assert!(!require_gpu);
            }
            _ => panic!("Expected BuiltinTest variant"),
        }
    }

    #[test]
    fn test_task_status_transitions() {
        let q = TaskStatus::Queued;
        assert!(q.can_transition_to(TaskStatus::Assigned));
        assert!(q.can_transition_to(TaskStatus::Cancelled));
        assert!(!q.can_transition_to(TaskStatus::Running));
        assert!(!q.can_transition_to(TaskStatus::Completed));

        let a = TaskStatus::Assigned;
        assert!(a.can_transition_to(TaskStatus::Running));
        assert!(a.can_transition_to(TaskStatus::Retried));
        assert!(a.can_transition_to(TaskStatus::Failed));
        assert!(a.can_transition_to(TaskStatus::TimedOut));

        let r = TaskStatus::Running;
        assert!(r.can_transition_to(TaskStatus::Completed));
        assert!(r.can_transition_to(TaskStatus::Failed));
        assert!(r.can_transition_to(TaskStatus::TimedOut));
        assert!(!r.can_transition_to(TaskStatus::Assigned));

        let c = TaskStatus::Completed;
        assert!(c.is_terminal());
        assert!(!c.can_transition_to(TaskStatus::Queued));
        assert!(!c.can_transition_to(TaskStatus::Running));
    }

    #[test]
    fn test_task_result_helpers() {
        let worker_id = Uuid::new_v4();
        let task_id = TaskId::new();

        let success = TaskResult::success(worker_id, task_id, "output", 150, true);
        assert!(success.is_success());
        assert!(success.is_gpu_executed);
        assert_eq!(success.exit_code, 0);

        let failure = TaskResult::failure(
            worker_id,
            task_id,
            1,
            "",
            "syntax error",
            200,
            Some("Failed execution".into()),
        );
        assert!(!failure.is_success());
        assert_eq!(failure.exit_code, 1);
    }

    #[test]
    fn test_task_serialization_roundtrip() {
        let spec = TaskSpec::ShellScript {
            script: "echo 'hello grid'".into(),
            interpreter: None,
            env: HashMap::new(),
        };
        let req = TaskRequirements::generic(2, 30);
        let task = Task::new(spec, req).with_tags(vec!["test".into(), "smoke".into()]);

        let json = serde_json::to_string(&task).unwrap();
        let deserialized: Task = serde_json::from_str(&json).unwrap();

        assert_eq!(task, deserialized);
    }

    #[test]
    fn test_task_bincode_serialization_roundtrip() {
        let specs = vec![
            TaskSpec::new_command("cargo", vec!["build".into(), "--release".into()]),
            TaskSpec::new_shell_script("echo 'testing bincode'"),
            TaskSpec::RustCompilation {
                crate_name: "test_crate".into(),
                source_files: [("src/lib.rs".to_string(), "pub fn f() {}".to_string())]
                    .into_iter()
                    .collect(),
                compiler_flags: vec!["--crate-type".into(), "lib".into()],
                target_dir: None,
            },
            TaskSpec::GpuCompute {
                kernel_name: "gemm".into(),
                input_data: vec![1, 2, 3, 4, 5],
                work_group_size: 32,
                simulated_matrix_dim: 128,
            },
            TaskSpec::BuiltinTest {
                test_name: "quick_test".into(),
                iterations: 500,
                duration_ms: 10,
                should_fail: false,
                require_gpu: true,
            },
        ];

        for spec in specs {
            let req = TaskRequirements::generic(4, 60);
            let task = Task::new(spec, req).with_tags(vec!["bincode".into()]);

            let encoded = bincode::serialize(&task).expect("bincode serialization failed");
            let decoded: Task =
                bincode::deserialize(&encoded).expect("bincode deserialization failed");

            assert_eq!(task, decoded);
        }
    }

    #[test]
    fn test_task_requirements_max_retries() {
        let req_default = TaskRequirements::default();
        assert_eq!(req_default.max_retries, None);

        let req_custom = TaskRequirements::generic(2, 30).with_max_retries(5);
        assert_eq!(req_custom.max_retries, Some(5));

        // Test JSON roundtrip preserves max_retries
        let json = serde_json::to_string(&req_custom).unwrap();
        let decoded: TaskRequirements = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.max_retries, Some(5));

        // Test backward compatibility: JSON without max_retries or vram_mb deserializes to None
        let legacy_json = r#"{"cpu_cores":1,"ram_mb":512,"gpu_required":false,"timeout_secs":60}"#;
        let decoded_legacy: TaskRequirements = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(decoded_legacy.max_retries, None);
        assert_eq!(decoded_legacy.vram_mb, None);
    }

    #[test]
    fn test_task_requirements_vram_mb() {
        let req_default = TaskRequirements::default();
        assert_eq!(req_default.vram_mb, None);
        assert_eq!(req_default.effective_vram_mb(), 0);
        assert!(!req_default.requires_gpu_or_vram());

        let req_zero = TaskRequirements::generic(2, 30).with_vram_mb(0);
        assert_eq!(req_zero.vram_mb, None);
        assert_eq!(req_zero.effective_vram_mb(), 0);
        assert!(!req_zero.gpu_required);

        let req_vram = TaskRequirements::generic(2, 30).with_vram_mb(8_192);
        assert_eq!(req_vram.vram_mb, Some(8_192));
        assert_eq!(req_vram.effective_vram_mb(), 8_192);
        assert!(req_vram.gpu_required);
        assert!(req_vram.requires_gpu_or_vram());

        let json = serde_json::to_string(&req_vram).unwrap();
        let decoded_json: TaskRequirements = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded_json, req_vram);

        let encoded = bincode::serialize(&req_vram).unwrap();
        let decoded_bin: TaskRequirements = bincode::deserialize(&encoded).unwrap();
        assert_eq!(decoded_bin, req_vram);

        let direct = TaskRequirements {
            vram_mb: Some(4_096),
            ..TaskRequirements::generic(1, 30)
        };
        assert!(!direct.gpu_required);
        assert!(direct.requires_gpu_or_vram());
        assert_eq!(direct.effective_vram_mb(), 4_096);
    }

    #[test]
    fn test_task_checkpoint_serialization_roundtrip() {
        let checkpoint = CheckpointData::new(42, Bytes::copy_from_slice(b"delta_state_payload"));
        assert_eq!(checkpoint.sequence, 42);
        assert_eq!(checkpoint.delta_state.as_bytes(), b"delta_state_payload");

        let task = Task::new(
            TaskSpec::BuiltinTest {
                test_name: "test".into(),
                iterations: 100,
                duration_ms: 0,
                should_fail: false,
                require_gpu: false,
            },
            TaskRequirements::generic(1, 10),
        )
        .with_checkpoint(checkpoint.clone());

        assert_eq!(task.latest_checkpoint, Some(checkpoint.clone()));

        // JSON roundtrip
        let json = serde_json::to_string(&task).unwrap();
        let decoded_json: Task = serde_json::from_str(&json).unwrap();
        assert_eq!(task, decoded_json);
        assert_eq!(decoded_json.latest_checkpoint, Some(checkpoint.clone()));

        // Bincode roundtrip
        let bin = bincode::serialize(&task).unwrap();
        let decoded_bin: Task = bincode::deserialize(&bin).unwrap();
        assert_eq!(task, decoded_bin);
        assert_eq!(decoded_bin.latest_checkpoint, Some(checkpoint));
    }

    #[test]
    fn test_generative_3d_spec_json_roundtrip() {
        let spec = Generative3DSpec::new_prompt("a cybernetic owl")
            .with_quality("high")
            .with_engine("sdf")
            .with_export_texture(false);

        let task_spec = TaskSpec::Generative3D(spec);
        let json = serde_json::to_string(&task_spec).expect("JSON serialization failed");

        // Verify JSON contains expected tag and flattened fields
        assert!(json.contains("\"type\":\"Generative3D\""));
        assert!(json.contains("\"prompt\":\"a cybernetic owl\""));
        assert!(json.contains("\"quality\":\"high\""));
        assert!(json.contains("\"engine_preference\":\"sdf\""));
        assert!(json.contains("\"export_texture\":false"));

        let decoded: TaskSpec = serde_json::from_str(&json).expect("JSON deserialization failed");
        assert_eq!(task_spec, decoded);
    }

    #[test]
    fn test_generative_3d_spec_bincode_roundtrip() {
        let spec = Generative3DSpec::new_image(Bytes::copy_from_slice(b"\x89PNG\r\n\x1a\n"))
            .with_quality("fast");
        let task_spec = TaskSpec::Generative3D(spec);

        let encoded = bincode::serialize(&task_spec).expect("Bincode serialization failed");
        let decoded: TaskSpec =
            bincode::deserialize(&encoded).expect("Bincode deserialization failed");
        assert_eq!(task_spec, decoded);
    }

    #[test]
    fn test_generative_3d_aliases_and_defaults() {
        let json_minimal = r#"{"type":"3d","prompt":"fantasy sword"}"#;
        let decoded: TaskSpec =
            serde_json::from_str(json_minimal).expect("Alias deserialization failed");

        match decoded {
            TaskSpec::Generative3D(s) => {
                assert_eq!(s.prompt, Some("fantasy sword".to_string()));
                assert_eq!(s.quality, "standard");
                assert!(s.export_texture);
                assert!(s.image_data.is_none());
                assert!(s.engine_preference.is_none());
            }
            _ => panic!("Expected Generative3D variant"),
        }
    }

    #[test]
    fn test_auto_rig_spec_serde_roundtrip() {
        let mesh_data = Bytes::copy_from_slice(b"glTF binary payload test");
        let spec = AutoRigSpec::new(mesh_data, "humanoid").with_provider("builtin");

        let task_spec = TaskSpec::AutoRig(spec);

        // JSON roundtrip
        let json = serde_json::to_string(&task_spec).unwrap();
        assert!(json.contains("\"type\":\"AutoRig\""));
        assert!(json.contains("\"rig_preset\":\"humanoid\""));
        let decoded_json: TaskSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(task_spec, decoded_json);

        // Bincode roundtrip
        let bin = bincode::serialize(&task_spec).unwrap();
        let decoded_bin: TaskSpec = bincode::deserialize(&bin).unwrap();
        assert_eq!(task_spec, decoded_bin);
    }

    #[test]
    fn test_auto_rig_aliases_and_defaults() {
        let json = r#"{"type":"auto_rig","input_mesh":"Z2xURg=="}"#;
        let decoded: TaskSpec = serde_json::from_str(json).expect("Deserialization failed");
        match decoded {
            TaskSpec::AutoRig(s) => {
                assert_eq!(s.rig_preset, "biped");
                assert_eq!(s.embed_animations, vec!["idle", "walk", "turnaround"]);
                assert!(s.preferred_provider.is_none());
            }
            _ => panic!("Expected AutoRig variant"),
        }
    }

    #[test]
    fn test_task_spec_3d_validation() {
        // Valid prompt
        assert!(TaskSpec::new_generative_3d("valid prompt")
            .validate()
            .is_ok());

        // Valid image
        assert!(
            TaskSpec::new_generative_3d_image(Bytes::from_static(b"image"))
                .validate()
                .is_ok()
        );

        // Invalid: empty prompt and no image
        let empty_prompt = TaskSpec::Generative3D(Generative3DSpec {
            prompt: Some("   ".to_string()),
            image_data: None,
            quality: "standard".to_string(),
            engine_preference: None,
            export_texture: true,
        });
        assert!(empty_prompt.validate().is_err());

        // Invalid: AutoRig empty mesh
        let empty_mesh = TaskSpec::AutoRig(AutoRigSpec::new(Bytes::new(), "biped"));
        assert!(empty_mesh.validate().is_err());

        // Invalid: AutoRig empty preset
        let empty_preset = TaskSpec::AutoRig(AutoRigSpec::new(Bytes::from_static(b"mesh"), "  "));
        assert!(empty_preset.validate().is_err());

        // Valid AutoRig presets, clips, and providers (case-insensitive & trimmed)
        for preset in ["biped", "quadruped", "generic", " Quadruped "] {
            let spec = AutoRigSpec::new(Bytes::from_static(b"mesh"), preset)
                .with_animations(vec!["IDLE".into(), " walk ".into(), "turnaround".into()])
                .with_provider(" Auto ");
            assert!(TaskSpec::AutoRig(spec).validate().is_ok());
        }
        assert!(TaskSpec::AutoRig(
            AutoRigSpec::new(Bytes::from_static(b"mesh"), "biped").with_animations(vec![])
        )
        .validate()
        .is_ok());
        for provider in ["auto", "builtin", "blender", "BLENDER"] {
            let spec =
                AutoRigSpec::new(Bytes::from_static(b"mesh"), "biped").with_provider(provider);
            assert!(TaskSpec::AutoRig(spec).validate().is_ok());
        }

        // Invalid AutoRig preset, clip, and provider
        assert!(
            TaskSpec::AutoRig(AutoRigSpec::new(Bytes::from_static(b"mesh"), "dragon"))
                .validate()
                .is_err()
        );
        assert!(TaskSpec::AutoRig(
            AutoRigSpec::new(Bytes::from_static(b"mesh"), "biped")
                .with_animations(vec!["run".into()])
        )
        .validate()
        .is_err());
        assert!(TaskSpec::AutoRig(
            AutoRigSpec::new(Bytes::from_static(b"mesh"), "biped").with_animations(vec!["".into()])
        )
        .validate()
        .is_err());
        assert!(TaskSpec::AutoRig(
            AutoRigSpec::new(Bytes::from_static(b"mesh"), "biped").with_provider("maya")
        )
        .validate()
        .is_err());
        assert!(TaskSpec::AutoRig(
            AutoRigSpec::new(Bytes::from_static(b"mesh"), "biped").with_provider("  ")
        )
        .validate()
        .is_err());
    }

    #[test]
    fn test_task_spec_3d_requires_gpu() {
        // Default / auto engine does NOT require GPU (CPU CI safe)
        let gen_auto = TaskSpec::new_generative_3d("mech");
        assert!(!gen_auto.requires_gpu());

        // Procedural SDF engine does NOT require GPU (CPU CI safe)
        let gen_cpu =
            TaskSpec::Generative3D(Generative3DSpec::new_prompt("cube").with_engine("sdf"));
        assert!(!gen_cpu.requires_gpu());

        // TripoSR engine is CPU-capable (does NOT require GPU)
        let gen_triposr = TaskSpec::Generative3D(
            Generative3DSpec::new_prompt("mech").with_engine(Engine3D::TripoSr),
        );
        assert!(!gen_triposr.requires_gpu());

        // Trellis engine does NOT require GPU (allows fast CPU cluster diagnostic rejection)
        let gen_trellis = TaskSpec::Generative3D(
            Generative3DSpec::new_prompt("mech").with_engine(Engine3D::Trellis),
        );
        assert!(!gen_trellis.requires_gpu());

        // AutoRig does NOT require GPU
        let rig = TaskSpec::new_auto_rig(Bytes::from_static(b"mesh"), "biped");
        assert!(!rig.requires_gpu());
    }

    #[test]
    fn test_engine_3d_parsing_and_validation() {
        assert_eq!("auto".parse::<Engine3D>().unwrap(), Engine3D::Auto);
        assert_eq!("sdf".parse::<Engine3D>().unwrap(), Engine3D::Sdf);
        assert_eq!("SDF".parse::<Engine3D>().unwrap(), Engine3D::Sdf);
        assert_eq!("triposr".parse::<Engine3D>().unwrap(), Engine3D::TripoSr);
        assert_eq!("TRIPOSR".parse::<Engine3D>().unwrap(), Engine3D::TripoSr);
        assert_eq!("trellis".parse::<Engine3D>().unwrap(), Engine3D::Trellis);

        let err = "rodin".parse::<Engine3D>().unwrap_err();
        assert!(err.contains("unknown 3D engine 'rodin'"));

        // Builder preserves raw string without falling back to Auto
        let spec = Generative3DSpec::new_prompt("robot").with_engine("rodin");
        assert_eq!(spec.engine_preference.as_deref(), Some("rodin"));
        assert!(spec.try_engine().is_err());
        assert_eq!(spec.engine(), Engine3D::Auto);

        // Validation rejects unknown engine
        let task = TaskSpec::Generative3D(spec);
        let val_err = task.validate().unwrap_err();
        assert!(val_err.contains("unknown 3D engine 'rodin'"));

        // Validation rejects unsupported trellis engine
        let trellis_spec = Generative3DSpec::new_prompt("robot").with_engine(Engine3D::Trellis);
        let trellis_task = TaskSpec::Generative3D(trellis_spec);
        let trellis_err = trellis_task.validate().unwrap_err();
        assert!(
            trellis_err.contains("Trellis 3D neural engine is not supported; use sdf or triposr")
        );
    }

    #[test]
    fn test_task_spec_task_type() {
        assert_eq!(TaskSpec::new_generative_3d("x").task_type(), "Generative3D");
        assert_eq!(
            TaskSpec::new_auto_rig(Bytes::new(), "biped").task_type(),
            "AutoRig"
        );
        assert_eq!(TaskSpec::new_command("ls", vec![]).task_type(), "Command");
    }

    #[test]
    fn test_task_result_asset_bytes_roundtrip() {
        let wid = Uuid::new_v4();
        let tid = TaskId::new();
        let payload = Bytes::copy_from_slice(b"glTF 2.0 binary asset mock");

        let mut res = TaskResult::success(wid, tid, "3D generation complete", 250, true);
        res = res.with_asset_bytes(payload.clone());

        assert_eq!(res.asset_bytes(), Some(&payload));

        // JSON roundtrip
        let json = serde_json::to_string(&res).expect("TaskResult JSON serialize failed");
        let decoded_json: TaskResult =
            serde_json::from_str(&json).expect("TaskResult JSON deserialize failed");
        assert_eq!(res, decoded_json);

        // Bincode roundtrip
        let bin = bincode::serialize(&res).expect("TaskResult Bincode serialize failed");
        let decoded_bin: TaskResult =
            bincode::deserialize(&bin).expect("TaskResult Bincode deserialize failed");
        assert_eq!(res, decoded_bin);

        // Verify None case omits asset_bytes in JSON
        let res_none = TaskResult::success(wid, tid, "done", 50, false);
        let json_none = serde_json::to_string(&res_none).unwrap();
        assert!(!json_none.contains("\"asset_bytes\""));
    }

    #[test]
    fn test_task_result_asset_bytes_backward_compat() {
        let worker_id = Uuid::new_v4();
        let task_id = TaskId::new();

        // 1. TaskResult::success without asset_bytes
        let res = TaskResult::success(worker_id, task_id, "build success", 120, false);
        assert!(res.asset_bytes.is_none());

        // In JSON, asset_bytes = None must be omitted from output
        let json = serde_json::to_string(&res).expect("serialize legacy TaskResult");
        assert!(
            !json.contains("asset_bytes"),
            "JSON should skip asset_bytes when None: {json}"
        );

        // 2. Deserializing legacy JSON (without asset_bytes field) must yield None
        let legacy_json = format!(
            r#"{{"worker_id":"{worker_id}","task_id":"{task_id}","exit_code":0,"stdout":"ok","stderr":"","execution_time_ms":100,"is_gpu_executed":false}}"#
        );
        let deser_legacy: TaskResult =
            serde_json::from_str(&legacy_json).expect("deserialize legacy json");
        assert_eq!(deser_legacy.asset_bytes, None);
        assert_eq!(deser_legacy.stdout.as_str(), "ok");
    }

    #[test]
    fn test_task_result_zero_copy_subslice_integrity() {
        // 1 MB binary payload; 64 KiB under Miri, which needs minutes for the larger one.
        let size: usize = if cfg!(miri) { 64 * 1024 } else { 1_000_000 };
        let raw_payload: Vec<u8> = (0..size).map(|i| (i % 256) as u8).collect();
        let original_bytes = Bytes::copy_from_slice(&raw_payload);

        let res = TaskResult::success(Uuid::new_v4(), TaskId::new(), "", 10, false)
            .with_asset_bytes(original_bytes.clone());

        let asset = res.asset_bytes.as_ref().unwrap();
        assert_eq!(asset.len(), size);

        // Subslice first 12 bytes (glTF header)
        let header = asset.slice(0..12);
        assert_eq!(header.len(), 12);
        assert_eq!(header.as_bytes(), &raw_payload[0..12]);

        // Subslice body (offset 12 to the end)
        let body = asset.slice(12..);
        assert_eq!(body.len(), size - 12);
        assert_eq!(body.as_bytes(), &raw_payload[12..]);

        // Zero copy verification: memory pointers point into the same allocation
        let base_ptr = asset.as_bytes().as_ptr();
        let body_ptr = body.as_bytes().as_ptr();
        // SAFETY: `asset` holds `size` bytes (at least 64 KiB), so `base_ptr + 12` stays inside
        // the allocation `base_ptr` points into, as `pointer::add` requires; the result is only
        // compared.
        assert_eq!(unsafe { base_ptr.add(12) }, body_ptr);
    }

    #[test]
    fn test_task_spec_conversion_parity() {
        let gen_spec = Generative3DSpec::new_prompt("cyberpunk character")
            .with_quality("standard")
            .with_engine("sdf");
        let rig_spec = AutoRigSpec::new(Bytes::copy_from_slice(b"dummy_mesh_geometry"), "biped");

        let specs = vec![
            TaskSpec::Generative3D(gen_spec),
            TaskSpec::AutoRig(rig_spec),
        ];

        for spec in specs {
            // TaskSpec -> HumanTaskSpec -> TaskSpec parity
            let human: HumanTaskSpec = spec.clone().into();
            let from_human: TaskSpec = human.into();
            assert_eq!(
                spec, from_human,
                "HumanTaskSpec From conversion parity failed"
            );

            // TaskSpec -> BinaryTaskSpec -> TaskSpec parity
            let binary: BinaryTaskSpec = spec.clone().into();
            let from_binary: TaskSpec = binary.into();
            assert_eq!(
                spec, from_binary,
                "BinaryTaskSpec From conversion parity failed"
            );
        }
    }

    #[test]
    fn test_full_task_3d_roundtrip() {
        let gen_spec = Generative3DSpec::new_prompt("sci-fi hovercraft")
            .with_quality("high")
            .with_engine("auto");
        let spec = TaskSpec::Generative3D(gen_spec);
        let reqs = TaskRequirements::gpu(120);
        let task = Task::new(spec, reqs).with_tags(vec!["3d".into(), "production".into()]);

        // Validation must pass (Generative3D requires GPU, requirements state gpu_required = true)
        assert!(task.validate().is_ok());

        // JSON roundtrip
        let json = serde_json::to_string(&task).expect("serialize Task with Generative3D");
        let deser_task: Task =
            serde_json::from_str(&json).expect("deserialize Task with Generative3D");
        assert_eq!(task, deser_task);

        // Bincode roundtrip
        let bin = bincode::serialize(&task).expect("bincode serialize Task with Generative3D");
        let deser_bin: Task =
            bincode::deserialize(&bin).expect("bincode deserialize Task with Generative3D");
        assert_eq!(task, deser_bin);
    }

    #[test]
    fn test_validate_generative_3d_sdf_aliases_and_auto_reject_image() {
        for alias in [
            "sdf",
            "tier0_sdf",
            "tier0",
            "tier-0",
            "procedural",
            "procedural_sdf",
        ] {
            let mut spec = Generative3DSpec::new_prompt("statue").with_engine(alias);
            spec.image_data = Some(Bytes::from_static(b"png_bytes"));
            let err = TaskSpec::Generative3D(spec)
                .validate()
                .expect_err(&format!("SDF alias '{alias}' must reject image input"));
            assert_eq!(
                err, "Tier 0 procedural SDF engine does not support image input (text prompt only)",
                "Unexpected error for SDF alias '{alias}'"
            );
        }

        for auto_pref in [None, Some(""), Some("auto")] {
            let mut spec = Generative3DSpec::new_prompt("statue");
            spec.engine_preference = auto_pref.map(str::to_string);
            spec.image_data = Some(Bytes::from_static(b"png_bytes"));
            let err = TaskSpec::Generative3D(spec)
                .validate()
                .expect_err("Auto engine must reject image input");
            assert_eq!(
                err,
                "Image input is only supported with neural 3D engines (e.g. triposr); the auto engine does not accept images"
            );
        }
    }

    fn workspace_task(name: &str) -> Task {
        Task::new(
            TaskSpec::new_command("cargo", vec!["test".into()]),
            TaskRequirements::default(),
        )
        .with_workspace(WorkspaceRef::new(name))
    }

    #[test]
    fn test_workspace_names_accepted() {
        for name in [
            "a",
            "0",
            "oxideswarm-claude",
            "repo_1.agent-2",
            "x.y",
            "console",
            "conx.txt",
            "com10",
            &"a".repeat(MAX_WORKSPACE_NAME_BYTES),
        ] {
            workspace_task(name)
                .validate()
                .unwrap_or_else(|e| panic!("name {name:?} refused: {e}"));
        }
    }

    #[test]
    fn test_workspace_names_refused() {
        let too_long = "a".repeat(MAX_WORKSPACE_NAME_BYTES + 1);
        for name in [
            "",
            "Foo",
            "fOo",
            "foo.",
            "foo..",
            ".foo",
            "_foo",
            "-foo",
            "con",
            "nul.txt",
            "com1",
            "lpt9.log",
            "aux.x.y",
            "a/b",
            "a\\b",
            "..",
            "a b",
            "a:b",
            "caf\u{e9}",
            "a\0b",
            too_long.as_str(),
        ] {
            assert!(
                workspace_task(name).validate().is_err(),
                "name {name:?} must be refused"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn test_workspace_task_spec_and_files_rules() {
        // Only Command and ShellScript.
        let mut t = workspace_task("ws");
        t.spec = TaskSpec::new_rust_compilation(
            "x",
            HashMap::from([("main.rs".to_string(), "fn main() {}".to_string())]),
            Vec::new(),
        );
        let err = t.validate().expect_err("RustCompilation must be refused");
        assert!(err.contains("Workspace tasks support"), "{err}");

        // No inputs or staged files.
        let mut t = workspace_task("ws");
        t.staged_files
            .push(StagedFile::new("a.txt", Bytes::from_static(b"x"), false));
        assert!(t.validate().unwrap_err().contains("cannot also carry"));
        let mut t = workspace_task("ws");
        t.inputs.push(crate::blob::TaskInput::tree(
            "src",
            crate::blob::BlobId([1; 32]),
            10,
        ));
        assert!(t.validate().unwrap_err().contains("cannot also carry"));

        // A source needs a sane manifest size.
        let t = workspace_task("ws");
        let mut ok = t.clone();
        ok.workspace = Some(WorkspaceRef::new("ws").with_tree(crate::blob::BlobId([2; 32]), 100));
        ok.validate().unwrap();
        let mut bad = t;
        bad.workspace = Some(WorkspaceRef::new("ws").with_tree(crate::blob::BlobId([2; 32]), 0));
        assert!(bad.validate().is_err());
    }

    // --- Extension slot (design 0082) ---------------------------------------------------------

    fn ext(id: u16, critical: bool, bytes: &[u8]) -> Extension {
        Extension {
            id,
            critical,
            bytes: bytes.to_vec(),
        }
    }

    fn command_task() -> Task {
        Task::new(
            TaskSpec::new_command("echo", vec!["hi".into()]),
            TaskRequirements::generic(1, 60),
        )
    }

    #[test]
    fn extensions_round_trip_in_bincode_and_json_and_default_to_empty() {
        let mut task = command_task();
        task.extensions = vec![ext(0x8001, false, &[0, 255]), ext(0x9999, true, &[])];
        task.requirements.extensions = vec![ext(0x8004, true, &[7; 3])];
        let bin = bincode::serialize(&task).unwrap();
        assert_eq!(bincode::deserialize::<Task>(&bin).unwrap(), task);
        let json = serde_json::to_string(&task).unwrap();
        assert!(json.contains(r#""bytes":"00ff""#), "{json}");
        assert_eq!(serde_json::from_str::<Task>(&json).unwrap(), task);

        // An empty list is one u64 length per list: 16 bytes more than a task without any.
        let plain = command_task();
        let mut grown = plain.clone();
        grown.extensions = vec![ext(1, false, &[1])];
        let delta =
            bincode::serialize(&grown).unwrap().len() - bincode::serialize(&plain).unwrap().len();
        assert_eq!(
            delta,
            2 + 1 + 8 + 1,
            "id + critical + length + bytes of one entry"
        );
    }

    #[test]
    fn an_unknown_non_critical_extension_is_accepted_and_kept() {
        let mut task = command_task();
        task.extensions = vec![ext(0x1234, false, b"future")];
        assert_eq!(task.validate(), Ok(()));
        let copy = task.clone();
        assert_eq!(copy.extensions, task.extensions);
        assert!(task.required_extension_ids().is_empty());
        let mut stripped = task.clone();
        stripped.strip_master_extensions();
        assert_eq!(stripped.extensions, task.extensions);
    }

    #[test]
    fn an_unknown_critical_extension_is_refused_naming_the_id() {
        let mut task = command_task();
        task.extensions = vec![ext(0x1234, true, b"limit")];
        let err = task.validate().unwrap_err();
        assert!(
            err.contains(&format!(
                "Task {} needs extension 4660, which this master does not support",
                task.id
            )),
            "{err}"
        );
        let err = task.validate_extensions("worker").unwrap_err();
        assert!(err.contains("which this worker does not support"), "{err}");
        // The requirements list counts too.
        let mut task = command_task();
        task.requirements.extensions = vec![ext(0x1235, true, b"")];
        assert!(task.validate().unwrap_err().contains("4661"));
    }

    #[test]
    fn known_extensions_follow_the_registry() {
        let mut task = command_task();
        // Known, right list, right critical bit, valid value.
        task.extensions = vec![ext(0x8001, false, b"x"), ext(0x8002, true, b"y")];
        task.requirements.extensions = vec![ext(0x8004, true, b"z")];
        assert_eq!(task.validate(), Ok(()));
        assert_eq!(task.required_extension_ids(), vec![0x8002, 0x8004]);

        // The critical bit is fixed by the registry (D2.6).
        let mut flipped = command_task();
        flipped.extensions = vec![ext(0x8002, false, b"y")];
        assert!(flipped
            .validate()
            .unwrap_err()
            .contains("must have critical = true"));
        flipped.extensions = vec![ext(0x8001, true, b"y")];
        assert!(flipped
            .validate()
            .unwrap_err()
            .contains("must have critical = false"));

        // An id in the wrong list is malformed, not unknown.
        let mut wrong = command_task();
        wrong.requirements.extensions = vec![ext(0x8002, true, b"y")];
        assert!(wrong
            .validate()
            .unwrap_err()
            .contains("belongs in the Task list"));

        // A value the decoder refuses.
        let mut bad = command_task();
        bad.extensions = vec![ext(0x8001, false, &[0xFF])];
        assert!(bad.validate().unwrap_err().contains("is invalid"));
    }

    #[test]
    fn duplicate_ids_and_id_zero_are_refused() {
        let mut task = command_task();
        task.extensions = vec![ext(0x4000, false, b"a"), ext(0x4000, false, b"b")];
        assert!(task.validate().unwrap_err().contains("more than once"));
        // The same id in the two lists is two lists, not a duplicate.
        let mut two_lists = command_task();
        two_lists.extensions = vec![ext(0x4000, false, b"a")];
        two_lists.requirements.extensions = vec![ext(0x4000, false, b"b")];
        assert_eq!(two_lists.validate(), Ok(()));
        let mut zero = command_task();
        zero.extensions = vec![ext(0, false, b"")];
        assert!(zero.validate().unwrap_err().contains("id 0 is invalid"));
    }

    #[test]
    fn extension_limits_are_enforced_on_count_size_and_total() {
        let mut task = command_task();
        task.extensions = (1..=MAX_EXTENSIONS_PER_LIST as u16)
            .map(|id| ext(0x4000 + id, false, b""))
            .collect();
        assert_eq!(task.validate(), Ok(()));
        task.extensions.push(ext(0x4100, false, b""));
        assert!(task.validate().unwrap_err().contains("17 extensions"));

        let mut one = command_task();
        one.extensions = vec![ext(0x4000, false, &vec![1; MAX_EXTENSION_BYTES])];
        assert_eq!(one.validate(), Ok(()));
        one.extensions = vec![ext(0x4000, false, &vec![1; MAX_EXTENSION_BYTES + 1])];
        assert!(one.validate().unwrap_err().contains("limit is 65536"));

        // 4 x 64 KiB is exactly the task limit; one more byte is over.
        let mut total = command_task();
        total.extensions = (0..3)
            .map(|i| ext(0x4000 + i, false, &vec![1; MAX_EXTENSION_BYTES]))
            .collect();
        total.requirements.extensions = vec![ext(0x4010, false, &vec![1; MAX_EXTENSION_BYTES])];
        assert_eq!(total.validate(), Ok(()));
        total.requirements.extensions.push(ext(0x4011, false, b"x"));
        assert!(total
            .validate()
            .unwrap_err()
            .contains("the limit is 262144"));
    }

    #[test]
    fn master_scope_extensions_are_stripped_and_worker_scope_ones_need_tags() {
        let mut task = command_task();
        task.extensions = vec![
            ext(0x8001, false, b"h"),
            ext(0x8002, true, b"w"),
            ext(0x8003, true, b"m"),
        ];
        task.requirements.extensions = vec![ext(0x8004, true, b"b")];
        // Master-scope 0x8003 needs no worker tag.
        assert_eq!(task.required_extension_ids(), vec![0x8002, 0x8004]);
        let placement = task.scheduling_placement().unwrap();
        assert_eq!(placement.extensions, vec![0x8002, 0x8004]);
        let id = uuid::Uuid::nil();
        let tags = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!placement.matches(id, "w", &tags(&["ext:32770"])));
        assert!(placement.matches(id, "w", &tags(&["ext:32770", "ext:32772"])));

        let mut sent = task.clone();
        sent.strip_master_extensions();
        let ids: Vec<u16> = sent.all_extensions().map(|e| e.id).collect();
        assert_eq!(ids, vec![0x8001, 0x8002, 0x8004]);
        assert_eq!(task.extensions.len(), 3, "the stored task keeps it");
    }

    #[test]
    fn worker_advertises_an_ext_tag_per_understood_extension() {
        let tags = worker_extension_tags();
        // Worker and Both scope only; the master-scope test entry is not advertised.
        assert_eq!(tags, vec!["ext:3", "ext:32769", "ext:32770", "ext:32772"]);
        for tag in &tags {
            assert!(crate::placement::validate_user_tag(tag).is_err());
        }
    }

    #[test]
    fn live_output_extension_validates_payload_and_stays_v10_compatible() {
        let mut task = Task::new(
            TaskSpec::command("echo", vec!["hi".into()]),
            TaskRequirements::generic(1, 64),
        );
        assert!(!task.has_live_output());
        task = task.with_live_output();
        assert!(task.has_live_output());
        assert_eq!(task.validate_extensions("master"), Ok(()));
        assert_eq!(task.validate_extensions("worker"), Ok(()));
        // Non-critical extension: does NOT require `ext:3` on placement, and is not withheld from v11.
        assert!(task.required_extension_ids().is_empty());
        assert!(!task.withheld_from_peer(11));
        assert!(task.for_peer(11).has_live_output());

        // Critical flag is rejected on the non-critical `live-output` extension.
        let mut bad_crit = task.clone();
        bad_crit.extensions[0].critical = true;
        assert!(bad_crit.validate_extensions("master").is_err());

        // Wrong payload bytes are rejected.
        for bad_bytes in [vec![], vec![0x00], vec![0x01, 0x02]] {
            let mut bad = task.clone();
            bad.extensions[0].bytes = bad_bytes;
            assert!(bad.validate_extensions("master").is_err());
        }
    }

    #[test]
    fn registry_ids_are_unique_nonzero_and_decoders_never_panic() {
        let mut ids: Vec<u16> = EXTENSION_REGISTRY.iter().map(|e| e.id).collect();
        ids.extend(TEST_EXTENSION_REGISTRY.iter().map(|e| e.id));
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len(), "duplicate registry id");
        assert!(ids.iter().all(|id| *id != 0));
        assert!(
            EXTENSION_REGISTRY
                .iter()
                .all(|e| e.id < EXPERIMENTAL_EXTENSION_ID_MIN),
            "no release entry in the experimental range"
        );
        assert!(TEST_EXTENSION_REGISTRY
            .iter()
            .all(|e| e.id >= EXPERIMENTAL_EXTENSION_ID_MIN));
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..2_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = (state >> 60) as usize;
            let bytes: Vec<u8> = (0..len).map(|i| (state >> (i % 8 * 8)) as u8).collect();
            for entry in EXTENSION_REGISTRY.iter().chain(TEST_EXTENSION_REGISTRY) {
                let _ = (entry.decode)(&bytes);
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn action_cache_validation_requires_declared_inputs_and_synced_workspace() {
        let bare = Task::new(
            TaskSpec::BuiltinTest {
                test_name: "cache-val".into(),
                iterations: 1,
                duration_ms: 1,
                should_fail: false,
                require_gpu: false,
            },
            TaskRequirements::generic(1, 30),
        )
        .with_action_cache();
        assert!(bare.validate().is_err());

        let unsynced_ws = Task::new(
            TaskSpec::Command {
                program: "echo".into(),
                args: vec!["hi".into()],
                env: HashMap::new(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 30),
        )
        .with_workspace(WorkspaceRef::new("persist"))
        .with_action_cache();
        assert!(unsynced_ws.validate().is_err());

        let mut with_staged = bare.clone();
        with_staged
            .staged_files
            .push(StagedFile::new("in.txt", b"data".to_vec(), false));
        assert!(with_staged.validate().is_ok());

        let mut with_input = Task::new(
            TaskSpec::Command {
                program: "echo".into(),
                args: vec!["hi".into()],
                env: HashMap::new(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 30),
        )
        .with_action_cache();
        with_input.inputs.push(crate::blob::TaskInput::file(
            "in.txt",
            crate::blob::BlobId::of(b"data"),
            4,
            false,
        ));
        assert!(with_input.validate().is_ok());

        let synced_ws = Task::new(
            TaskSpec::Command {
                program: "echo".into(),
                args: vec!["hi".into()],
                env: HashMap::new(),
                working_dir: None,
                stdin: None,
            },
            TaskRequirements::generic(1, 30),
        )
        .with_workspace(
            WorkspaceRef::new("persist").with_tree(crate::blob::BlobId::of(b"tree"), 16),
        )
        .with_action_cache();
        assert!(synced_ws.validate().is_ok());
    }

    #[test]
    fn task_result_from_bincode_bytes_decodes_v11_v10_and_legacy_schemas() {
        let worker = Uuid::new_v4();
        let tid = TaskId::new();
        let result = TaskResult::success(worker, tid, "ok", 12, false).with_cached(true);

        let v11_bytes = bincode::serialize(&result).expect("serialize v11");
        let decoded_v11 = TaskResult::from_bincode_bytes(&v11_bytes).expect("decode v11");
        assert!(decoded_v11.cached);

        let v10_bytes =
            bincode::serialize(&LegacyV10BinaryTaskResult::from(&result)).expect("serialize v10");
        let decoded_v10 = TaskResult::from_bincode_bytes(&v10_bytes).expect("decode v10");
        assert!(!decoded_v10.cached);
        assert_eq!(decoded_v10.stdout.as_bytes(), b"ok");

        let legacy = LegacyBinaryTaskResult {
            worker_id: worker,
            task_id: tid,
            exit_code: 0,
            stdout: Bytes::from_static(b"legacy"),
            stderr: Bytes::new(),
            execution_time_ms: 5,
            is_gpu_executed: false,
            device_name: None,
            error: None,
        };
        let legacy_bytes = bincode::serialize(&legacy).expect("serialize legacy");
        let decoded_legacy = TaskResult::from_bincode_bytes(&legacy_bytes).expect("decode legacy");
        assert!(!decoded_legacy.cached);
        assert_eq!(decoded_legacy.stdout.as_bytes(), b"legacy");
    }

    #[test]
    fn human_task_result_missing_cached_defaults_to_false() {
        let v10_res = TaskResult::success(Uuid::new_v4(), TaskId::new(), "hi", 1, false);
        let json = serde_json::to_string(&HumanLegacyV10TaskResult::from(&v10_res))
            .expect("serialize v10 json");
        assert!(!json.contains("cached"));
        let decoded: TaskResult = serde_json::from_str(&json).expect("decode v11 from v10 json");
        assert!(!decoded.cached);
    }

    #[test]
    fn test_bytes_accessors_traits_and_serde_visitors() {
        use serde::de::value::{BytesDeserializer, Error as ValueError};
        use serde::de::{Deserializer, Visitor};
        use std::borrow::Borrow;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let b = Bytes::from("hello");
        let b2 = Bytes::from("world");
        let non_utf8 = Bytes::from(vec![0xffu8, 0x80]);

        assert_eq!(b.as_slice(), b"hello");
        assert_eq!(b.clone().into_bytes(), bytes::Bytes::from_static(b"hello"));
        assert_eq!(b.inner(), &bytes::Bytes::from_static(b"hello"));

        let deref_str: &str = &b;
        assert_eq!(deref_str, "hello");
        let as_u8: &[u8] = b.as_ref();
        assert_eq!(as_u8, b"hello");
        let as_str: &str = b.as_ref();
        assert_eq!(as_str, "hello");
        let borrowed: &[u8] = Borrow::<[u8]>::borrow(&b);
        assert_eq!(borrowed, b"hello");

        assert_eq!(format!("{b:?}"), "\"hello\"");
        assert!(format!("{non_utf8:?}").contains("ff"));

        assert_eq!(Bytes::from(bytes::Bytes::from_static(b"abc")), "abc");
        assert_eq!(
            bytes::Bytes::from(Bytes::from("abc")),
            bytes::Bytes::from_static(b"abc")
        );
        assert_eq!(Bytes::from(String::from("abc")), "abc");
        assert_eq!(Bytes::from(&b"abc"[..]), "abc");

        assert_eq!(b, Bytes::from("hello"));
        assert_ne!(b, b2);
        assert!(<str as PartialEq<Bytes>>::eq("hello", &b));
        assert!(!<str as PartialEq<Bytes>>::eq("world", &b));

        assert_eq!(b[0], b'h');
        assert_eq!(b[4], b'o');

        let from_u8: Bytes = [1u8, 2, 3].into_iter().collect();
        assert_eq!(from_u8.as_slice(), &[1, 2, 3]);
        let from_ref_u8: Bytes = [4u8, 5].iter().collect();
        assert_eq!(from_ref_u8.as_slice(), &[4, 5]);
        let from_i32: Bytes = [65i32, 66].into_iter().collect();
        assert_eq!(from_i32.as_slice(), b"AB");

        let hash_of = |v: &Bytes| {
            let mut h = DefaultHasher::new();
            v.hash(&mut h);
            h.finish()
        };
        assert_ne!(hash_of(&b), hash_of(&b2));

        let json_err = serde_json::from_str::<Bytes>("true")
            .unwrap_err()
            .to_string();
        assert!(
            json_err.contains("a byte array, slice, or string"),
            "unexpected BytesVisitor expecting message: {json_err}"
        );

        let via_visit_bytes =
            bytes_serde::deserialize(BytesDeserializer::<ValueError>::new(b"raw")).unwrap();
        assert_eq!(via_visit_bytes.as_slice(), b"raw");

        struct BadOptionDeserializer;
        impl<'de> Deserializer<'de> for BadOptionDeserializer {
            type Error = ValueError;

            fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                visitor.visit_u64(1)
            }

            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map struct enum identifier ignored_any
            }
        }
        let opt_err = opt_bytes_serde::deserialize(BadOptionDeserializer)
            .unwrap_err()
            .to_string();
        assert!(
            opt_err.contains("an optional byte sequence, string, or array"),
            "unexpected OptBytesVisitor expecting message: {opt_err}"
        );
    }

    #[test]
    fn test_task_id_requirements_and_engine3d_helpers() {
        let uuid = Uuid::new_v4();
        let id = TaskId::from_uuid(uuid);
        assert_eq!(id.as_uuid(), &uuid);
        assert_eq!(id.into_uuid(), uuid);
        assert_eq!(uuid.to_string().parse::<TaskId>().unwrap(), id);
        assert!("not-a-uuid".parse::<TaskId>().is_err());

        let req = TaskRequirements::generic(4, 90);
        assert_eq!(req.cpu_cores, 4);
        assert_eq!(req.ram_mb, 512);
        assert_eq!(req.timeout_secs, 90);
        assert!(!req.gpu_required);
        assert!(req.validate().is_ok());

        let bad_req = TaskRequirements::generic(1, 0);
        assert!(bad_req
            .validate()
            .unwrap_err()
            .contains("timeout_secs must be greater than 0"));

        assert!(Engine3D::Auto.is_cpu_capable());
        assert!(Engine3D::Sdf.is_cpu_capable());
        assert!(Engine3D::Sdf.is_procedural());
        assert!(!Engine3D::Auto.is_procedural());
        assert!(!Engine3D::TripoSr.is_procedural());
        assert!(Engine3D::TripoSr.requires_python());
        assert!(Engine3D::Trellis.requires_python());
        assert!(!Engine3D::Auto.requires_python());
        assert!(!Engine3D::Sdf.requires_python());

        assert_eq!(format!("{}", Engine3D::TripoSr), "triposr");
        assert_eq!(Engine3D::try_from("sdf").unwrap(), Engine3D::Sdf);
        assert!(Engine3D::try_from("bogus").is_err());
        assert_eq!(
            Engine3D::try_from("triposr".to_string()).unwrap(),
            Engine3D::TripoSr
        );
        assert!(Engine3D::try_from("bogus".to_string()).is_err());
        assert_eq!(String::from(&Engine3D::Trellis), "trellis");
        assert_eq!(
            serde_json::from_str::<Engine3D>(r#""sdf""#).unwrap(),
            Engine3D::Sdf
        );

        let gen = Generative3DSpec::new_prompt("cube").with_engine("sdf");
        assert_eq!(gen.engine(), Engine3D::Sdf);

        let gpu_builtin = TaskSpec::BuiltinTest {
            test_name: "hash_compute".to_string(),
            iterations: 10,
            duration_ms: 0,
            should_fail: false,
            require_gpu: true,
        };
        assert!(gpu_builtin.requires_gpu());
    }

    #[test]
    fn test_size_constants_and_validate_relative_sandbox_path() {
        assert_eq!(MAX_STAGED_FILE_BYTES, 33_554_432);
        assert_eq!(MAX_AGGREGATE_STAGED_BYTES, 33_554_432);
        assert_eq!(MAX_OUTPUT_ARTIFACT_BYTES, 10_485_760);
        assert_eq!(MAX_AGGREGATE_ARTIFACT_BYTES, 33_554_432);

        assert_eq!(
            validate_relative_sandbox_path("data\\sub//./file.txt").unwrap(),
            "data/sub/file.txt"
        );
        // Leading '/' or '\' must fail as an absolute path before the colon check.
        assert!(validate_relative_sandbox_path("/a:b")
            .unwrap_err()
            .contains("Absolute paths are prohibited"));
        assert!(validate_relative_sandbox_path("\\a:b")
            .unwrap_err()
            .contains("Absolute paths are prohibited"));
        assert!(validate_relative_sandbox_path("../escape").is_err());
        assert!(validate_relative_sandbox_path("sub/CON.txt").is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: ring detects CPU features in C and assembly")]
    fn test_sha256_hex_staged_file_and_output_artifact() {
        let expected_hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let digest = sha256_digest(b"abc");
        assert_eq!(hex_encode(&digest), expected_hex);

        let sf = StagedFile::new("in/a.bin", b"abc".as_slice(), false);
        assert!(sf.verify_checksum());
        assert_eq!(sf.sha256_hex(), expected_hex);

        let mut sf_bad_size = sf.clone();
        sf_bad_size.size += 1;
        assert!(!sf_bad_size.verify_checksum());

        let mut sf_bad_hash = sf.clone();
        sf_bad_hash.sha256[0] ^= 0xff;
        assert!(!sf_bad_hash.verify_checksum());

        let oa = OutputArtifact::new("out/b.bin", b"abc".as_slice());
        assert!(oa.verify_checksum());
        assert_eq!(oa.sha256_hex(), expected_hex);
        assert_eq!(oa.content().as_slice(), b"abc");

        let mut oa_bad_size = oa.clone();
        oa_bad_size.size += 1;
        assert!(!oa_bad_size.verify_checksum());

        let mut oa_bad_hash = oa.clone();
        oa_bad_hash.sha256[0] ^= 0xff;
        assert!(!oa_bad_hash.verify_checksum());
    }

    #[test]
    fn test_workspace_validate_task_helpers_result_and_status() {
        let exact_ws = WorkspaceRef::new("ws-max").with_tree(
            crate::blob::BlobId([1; 32]),
            crate::blob::MAX_MANIFEST_BYTES,
        );
        assert!(exact_ws.validate().is_ok());

        let over_ws = WorkspaceRef::new("ws-over").with_tree(
            crate::blob::BlobId([1; 32]),
            crate::blob::MAX_MANIFEST_BYTES + 1,
        );
        assert!(over_ws.validate().is_err());

        let base = command_task();
        assert!(!base.uses_blobs());
        assert!(!base.is_repeatable());

        let with_input = command_task().with_input(crate::blob::TaskInput::file(
            "a.txt",
            crate::blob::BlobId([2; 32]),
            1,
            false,
        ));
        assert!(with_input.uses_blobs());

        let with_glob = command_task().with_output_glob("out/*.txt");
        assert!(with_glob.uses_blobs());

        let mut repeatable = command_task().with_tags(vec![
            crate::placement::OPT_REPEATABLE_TAG.to_string(),
            "require:os=linux".to_string(),
        ]);
        assert!(repeatable.is_repeatable());
        assert_eq!(repeatable.placement().unwrap().os.as_deref(), Some("linux"));

        repeatable.update_checkpoint(CheckpointData::new(7, b"cp".as_slice()));
        assert_eq!(repeatable.latest_checkpoint.as_ref().unwrap().sequence, 7);

        let wid = Uuid::new_v4();
        let tid = TaskId::new();
        let mut ok_res = TaskResult::success(wid, tid, "ok", 5, false);
        assert!(ok_res.is_success());
        ok_res.set_asset_bytes(Some(Bytes::from("glb")));
        assert_eq!(ok_res.asset_bytes(), Some(&Bytes::from("glb")));
        ok_res.set_asset_bytes(None);
        assert_eq!(ok_res.asset_bytes(), None);

        let err_zero = TaskResult::failure(wid, tid, 0, "", "", 1, Some("framework err".into()));
        assert!(!err_zero.is_success());
        let nonzero_no_err = TaskResult::failure(wid, tid, 1, "", "", 1, None);
        assert!(!nonzero_no_err.is_success());

        assert!(!TaskStatus::Queued.is_terminal());
        assert!(TaskStatus::Completed.is_terminal());
        assert!(TaskStatus::Assigned.is_active());
        assert!(TaskStatus::Running.is_active());
        assert!(!TaskStatus::Queued.is_active());
        assert!(!TaskStatus::Completed.is_active());
        assert_eq!(TaskStatus::Running.to_string(), "Running");
        assert_eq!(TaskStatus::TimedOut.to_string(), "TimedOut");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri: 32 MiB allocation is slow under Miri")]
    fn test_task_validate_staged_file_size_boundaries() {
        let buf_32m = Bytes::from(vec![0u8; MAX_STAGED_FILE_BYTES]);
        let make_staged = |path: &str, data: Bytes| StagedFile {
            path: path.to_string(),
            size: data.len() as u64,
            sha256: [0u8; 32],
            executable: false,
            data,
        };

        let exact_single =
            command_task().with_staged_file(make_staged("exact.bin", buf_32m.clone()));
        assert_eq!(exact_single.validate(), Ok(()));

        let over_single = command_task().with_staged_file(make_staged(
            "over.bin",
            Bytes::from(vec![0u8; MAX_STAGED_FILE_BYTES + 1]),
        ));
        assert!(over_single
            .validate()
            .unwrap_err()
            .contains("single file limit"));

        let half = buf_32m.slice(0..(MAX_STAGED_FILE_BYTES / 2));
        let exact_agg = command_task().with_staged_files(vec![
            make_staged("a.bin", half.clone()),
            make_staged("b.bin", half.clone()),
        ]);
        assert_eq!(exact_agg.validate(), Ok(()));

        let over_agg = command_task().with_staged_files(vec![
            make_staged("a.bin", half.clone()),
            make_staged("b.bin", half),
            make_staged("c.bin", buf_32m.slice(0..1)),
        ]);
        assert!(over_agg
            .validate()
            .unwrap_err()
            .contains("Aggregate staged files size exceeds"));
    }
}
