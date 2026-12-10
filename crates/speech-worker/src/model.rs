use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use ort::environment::Environment;
use ort::session::builder::AutoDevicePolicy;
use ort::session::{Session, SessionInputValue, SessionOutputs};
use ort::value::{DynValue, Outlet, Tensor, TensorElementType, ValueType};
use serde::Deserialize;
use thiserror::Error;

use crate::engine::EngineError;
use crate::greedy::{Encoded, Hidden, Prediction, Scorer};
use crate::words::{Vocabulary, VocabularyError};

const FORMAT: u32 = 1;
const FRONTEND: &str = "stream_frontend.onnx";
const STEP: &str = "stream_step.onnx";
const DECODER: &str = "decoder.onnx";
const JOINT: &str = "joint.onnx";
const VOCABULARY: &str = "vocab.txt";
const FILES: [&str; 5] = [FRONTEND, STEP, DECODER, JOINT, VOCABULARY];
const FRONTEND_STATES: usize = 4;
const STEP_STATES: usize = 54;
const MELS: usize = 64;
pub(crate) const PACKET: usize = 64;
const PACKET_ENCODED: usize = 16;
const CONTEXT: i64 = 16;
const WIDTH: i64 = 768;
const HIDDEN: i64 = 320;
const CLASSES: i64 = 1025;
const DYNAMIC: i64 = -1;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ModelError {
    #[error("no model directory at {}", .0.display())]
    NoDirectory(PathBuf),
    #[error("cannot read {}: {message}", path.display())]
    Unreadable { path: PathBuf, message: String },
    #[error("{} is not a model manifest: {message}", path.display())]
    Manifest { path: PathBuf, message: String },
    #[error("the model format is {0} instead of 1")]
    Format(u32),
    #[error("the manifest names the files {0:?}, not the five files of the model")]
    Files(Vec<String>),
    #[error("{} is missing", .0.display())]
    Missing(PathBuf),
    #[error("{} has {found} bytes instead of {listed}", path.display())]
    Size {
        path: PathBuf,
        listed: u64,
        found: u64,
    },
    #[error("the manifest lists {found} shapes in {list} instead of {expected}")]
    StateCount {
        list: &'static str,
        expected: usize,
        found: usize,
    },
    #[error("shape {index} of {list} cannot be a state: {shape:?}")]
    StateShape {
        list: &'static str,
        index: usize,
        shape: Vec<i64>,
    },
    #[error("the graph has no port {0}")]
    NoPort(String),
    #[error("port {name} has the type {found:?} instead of {expected:?}")]
    PortType {
        name: String,
        expected: Option<TensorElementType>,
        found: Option<TensorElementType>,
    },
    #[error("port {name} has the shape {found:?} instead of {expected:?}")]
    PortShape {
        name: String,
        expected: Vec<i64>,
        found: Vec<i64>,
    },
    #[error("the graph has the unknown port {0}")]
    UnknownPort(String),
    #[error("{file}: {source}")]
    Graph {
        file: &'static str,
        source: Box<ModelError>,
    },
    #[error("ONNX Runtime did not start: {0}")]
    Runtime(String),
    #[error("cannot open {}: {message}", path.display())]
    Session { path: PathBuf, message: String },
    #[error("{}: {source}", path.display())]
    Vocabulary {
        path: PathBuf,
        source: VocabularyError,
    },
}

/// Answers the one ONNX Runtime environment of the process.
pub fn environment() -> Result<&'static Environment, ModelError> {
    static ENVIRONMENT: OnceLock<Result<Environment, String>> = OnceLock::new();
    let environment = ENVIRONMENT.get_or_init(|| {
        let builder = ort::init().with_name("mimi-speech").with_telemetry(false);
        match builder.build() {
            Ok(environment) => Ok(environment),
            Err(error) => Err(error.to_string()),
        }
    });
    match environment {
        Ok(environment) => Ok(environment),
        Err(message) => Err(ModelError::Runtime(message.clone())),
    }
}

/// Opens a graph on the CPU with the thread counts of the worker.
pub fn session(environment: &Environment, path: &Path) -> Result<Session, ModelError> {
    fn open(environment: &Environment, path: &Path) -> ort::Result<Session> {
        Session::builder(environment)?
            .with_auto_device(AutoDevicePolicy::PreferCPU)?
            .with_intra_threads(2)?
            .with_inter_threads(1)?
            .commit_from_file(path)
    }

    open(environment, path).map_err(|error| ModelError::Session {
        path: path.to_owned(),
        message: error.to_string(),
    })
}

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub frontend_states: Vec<Vec<i64>>,
    pub states: Vec<Vec<i64>>,
    pub files: BTreeMap<String, Listed>,
}

#[derive(Debug, Deserialize)]
pub struct Listed {
    pub bytes: u64,
}

/// Reads `manifest.json` and checks it against the files of the directory.
pub fn manifest(dir: &Path) -> Result<Manifest, ModelError> {
    if !dir.is_dir() {
        return Err(ModelError::NoDirectory(dir.to_owned()));
    }
    let path = dir.join("manifest.json");
    let text = read(&path)?;
    let manifest: Manifest = match serde_json::from_str(&text) {
        Ok(manifest) => manifest,
        Err(error) => {
            return Err(ModelError::Manifest {
                path,
                message: error.to_string(),
            });
        }
    };
    let Manifest {
        format,
        frontend_states,
        states,
        files,
    } = &manifest;

    if *format != FORMAT {
        return Err(ModelError::Format(*format));
    }
    let mut expected = FILES;
    expected.sort_unstable();
    if !files.keys().eq(expected) {
        let mut found = Vec::new();
        for name in files.keys() {
            found.push(name.clone());
        }
        return Err(ModelError::Files(found));
    }
    for (name, Listed { bytes }) in files {
        let path = dir.join(name);
        let found = match fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(ModelError::Missing(path));
            }
            Err(error) => {
                return Err(ModelError::Unreadable {
                    path,
                    message: error.to_string(),
                });
            }
        };
        if found != *bytes {
            return Err(ModelError::Size {
                path,
                listed: *bytes,
                found,
            });
        }
    }
    check_states("frontend_states", frontend_states, FRONTEND_STATES)?;
    check_states("states", states, STEP_STATES)?;
    Ok(manifest)
}

fn read(path: &Path) -> Result<String, ModelError> {
    fs::read_to_string(path).map_err(|error| ModelError::Unreadable {
        path: path.to_owned(),
        message: error.to_string(),
    })
}

fn check_states(
    list: &'static str,
    shapes: &[Vec<i64>],
    expected: usize,
) -> Result<(), ModelError> {
    if shapes.len() != expected {
        return Err(ModelError::StateCount {
            list,
            expected,
            found: shapes.len(),
        });
    }
    for (index, shape) in shapes.iter().enumerate() {
        let ranked = shape.len() == 3 || shape.len() == 4;
        if !ranked || elements(shape).is_none() {
            return Err(ModelError::StateShape {
                list,
                index,
                shape: shape.clone(),
            });
        }
    }
    Ok(())
}

fn elements(shape: &[i64]) -> Option<usize> {
    let mut count: usize = 1;
    for dim in shape {
        let dim = usize::try_from(*dim).ok()?;
        if dim == 0 {
            return None;
        }
        count = count.checked_mul(dim)?;
    }
    Some(count)
}

/// Port is one input or output of a graph, with -1 for a dynamic dimension and no kind when it is
/// not a tensor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub name: String,
    pub kind: Option<TensorElementType>,
    pub dims: Vec<i64>,
}

/// Checks that the ports found in a graph are the expected ones.
pub fn check(expected: &[Port], found: &[Port]) -> Result<(), ModelError> {
    let mut ports = BTreeMap::new();
    for port in found {
        ports.insert(port.name.as_str(), port);
    }
    for Port { name, kind, dims } in expected {
        let Some(port) = ports.remove(name.as_str()) else {
            return Err(ModelError::NoPort(name.clone()));
        };
        if port.kind != *kind {
            return Err(ModelError::PortType {
                name: name.clone(),
                expected: *kind,
                found: port.kind,
            });
        }
        if !fits(&port.dims, dims) {
            return Err(ModelError::PortShape {
                name: name.clone(),
                expected: dims.clone(),
                found: port.dims.clone(),
            });
        }
    }
    if let Some(name) = ports.keys().next() {
        return Err(ModelError::UnknownPort((*name).to_owned()));
    }
    Ok(())
}

fn fits(shape: &[i64], expected: &[i64]) -> bool {
    if shape.len() != expected.len() {
        return false;
    }
    for (dim, expected) in shape.iter().zip(expected) {
        if *dim != DYNAMIC && *expected != DYNAMIC && dim != expected {
            return false;
        }
    }
    true
}

fn ports(outlets: &[Outlet]) -> Vec<Port> {
    let mut ports = Vec::new();
    for outlet in outlets {
        let (kind, dims) = match outlet.dtype() {
            ValueType::Tensor {
                ty,
                shape,
                dimension_symbols: _,
            } => (Some(*ty), shape.to_vec()),
            ValueType::Sequence(_)
            | ValueType::Map { key: _, value: _ }
            | ValueType::Optional(_) => (None, Vec::new()),
        };
        ports.push(Port {
            name: outlet.name().to_owned(),
            kind,
            dims,
        });
    }
    ports
}

fn float(name: &str, dims: &[i64]) -> Port {
    Port {
        name: name.to_owned(),
        kind: Some(TensorElementType::Float32),
        dims: dims.to_vec(),
    }
}

fn int(name: &str, dims: &[i64]) -> Port {
    Port {
        name: name.to_owned(),
        kind: Some(TensorElementType::Int64),
        dims: dims.to_vec(),
    }
}

struct Signature {
    inputs: Vec<Port>,
    outputs: Vec<Port>,
}

fn frontend_signature(states: &[Vec<i64>]) -> Signature {
    let mut inputs = vec![
        float("features", &[1, MELS as i64, DYNAMIC]),
        int("feature_lengths", &[1]),
    ];
    let mut outputs = vec![
        float("pre_encoded", &[1, DYNAMIC, WIDTH]),
        int("encoded_lengths", &[1]),
    ];
    for (index, shape) in states.iter().enumerate() {
        inputs.push(float(&format!("front_{index}"), shape));
        outputs.push(float(&format!("next_front_{index}"), shape));
    }
    Signature { inputs, outputs }
}

fn step_signature(states: &[Vec<i64>]) -> Signature {
    let mut inputs = vec![
        float("features", &[1, DYNAMIC, WIDTH]),
        int("feature_lengths", &[1]),
        int("context_frames", &[1]),
        int("position", &[1]),
        int("cache_valid", &[1]),
    ];
    let mut outputs = vec![
        float("encoded", &[1, WIDTH, DYNAMIC]),
        int("encoded_lengths", &[1]),
        int("next_position", &[1]),
        int("next_cache_valid", &[1]),
    ];
    for (index, shape) in states.iter().enumerate() {
        inputs.push(float(&format!("cache_{index}"), shape));
        outputs.push(float(&format!("next_cache_{index}"), shape));
    }
    Signature { inputs, outputs }
}

fn decoder_signature() -> Signature {
    Signature {
        inputs: vec![
            int("x", &[1, 1]),
            float("hi", &[1, 1, HIDDEN]),
            float("ci", &[1, 1, HIDDEN]),
        ],
        outputs: vec![
            float("dec", &[1, 1, HIDDEN]),
            float("ho", &[1, 1, HIDDEN]),
            float("co", &[1, 1, HIDDEN]),
        ],
    }
}

fn joint_signature() -> Signature {
    Signature {
        inputs: vec![
            float("enc", &[1, WIDTH, DYNAMIC]),
            float("dec", &[1, HIDDEN, 1]),
        ],
        outputs: vec![float("joint", &[1, DYNAMIC, 1, CLASSES])],
    }
}

fn graph(
    environment: &Environment,
    dir: &Path,
    file: &'static str,
    signature: Signature,
) -> Result<Session, ModelError> {
    let session = session(environment, &dir.join(file))?;
    let Signature { inputs, outputs } = signature;
    check(&inputs, &ports(session.inputs()))
        .and_then(|()| check(&outputs, &ports(session.outputs())))
        .map_err(|source| ModelError::Graph {
            file,
            source: Box::new(source),
        })?;
    Ok(session)
}

/// LaneState is what the acoustic graphs carry from one packet of a lane to the next.
#[derive(Debug)]
pub struct LaneState {
    frontend: Vec<DynValue>,
    cache: Vec<DynValue>,
    position: DynValue,
    cache_valid: DynValue,
}

#[derive(Debug)]
pub struct Model {
    frontend: Session,
    step: Session,
    decoder: Session,
    joint: Session,
    vocabulary: Arc<Vocabulary>,
    frontend_states: Vec<Vec<i64>>,
    states: Vec<Vec<i64>>,
}

impl Model {
    pub fn open(dir: &Path) -> Result<Self, ModelError> {
        let Manifest {
            format: _,
            frontend_states,
            states,
            files: _,
        } = manifest(dir)?;
        let environment = environment()?;
        let frontend = graph(
            environment,
            dir,
            FRONTEND,
            frontend_signature(&frontend_states),
        )?;
        let step = graph(environment, dir, STEP, step_signature(&states))?;
        let decoder = graph(environment, dir, DECODER, decoder_signature())?;
        let joint = graph(environment, dir, JOINT, joint_signature())?;

        let path = dir.join(VOCABULARY);
        let vocabulary = match Vocabulary::parse(&read(&path)?) {
            Ok(vocabulary) => Arc::new(vocabulary),
            Err(source) => return Err(ModelError::Vocabulary { path, source }),
        };

        Ok(Self {
            frontend,
            step,
            decoder,
            joint,
            vocabulary,
            frontend_states,
            states,
        })
    }

    pub fn vocabulary(&self) -> Arc<Vocabulary> {
        Arc::clone(&self.vocabulary)
    }

    /// Answers the state of a lane that has heard nothing.
    pub fn fresh(&self) -> Result<LaneState, EngineError> {
        Ok(LaneState {
            frontend: zeros(&self.frontend_states)?,
            cache: zeros(&self.states)?,
            position: tensor(vec![1], vec![0_i64])?,
            cache_valid: tensor(vec![1], vec![0_i64])?,
        })
    }

    /// Encodes the `frames` first mel frames of `mel`, one packet at most.
    pub fn encode(
        &mut self,
        state: &mut LaneState,
        mel: &[f32],
        frames: usize,
    ) -> Result<Encoded, EngineError> {
        let features = features(mel, frames)?;
        let mut inputs = vec![
            owned(
                "features",
                tensor(vec![1, MELS as i64, PACKET as i64], features)?,
            ),
            owned("feature_lengths", tensor(vec![1], vec![frames as i64])?),
        ];
        for (index, value) in state.frontend.iter().enumerate() {
            inputs.push((format!("front_{index}"), SessionInputValue::from(value)));
        }
        let mut outputs = self.frontend.run(inputs).map_err(failed)?;
        let pre_encoded = take(&mut outputs, "pre_encoded")?;
        let lengths = take(&mut outputs, "encoded_lengths")?;
        let mut next_frontend = Vec::new();
        for index in 0..state.frontend.len() {
            next_frontend.push(take(&mut outputs, &format!("next_front_{index}"))?);
        }

        let mut inputs = vec![
            owned("features", pre_encoded),
            owned("feature_lengths", lengths),
            owned("context_frames", tensor(vec![1], vec![CONTEXT])?),
        ];
        inputs.push((
            "position".to_owned(),
            SessionInputValue::from(&state.position),
        ));
        inputs.push((
            "cache_valid".to_owned(),
            SessionInputValue::from(&state.cache_valid),
        ));
        for (index, value) in state.cache.iter().enumerate() {
            inputs.push((format!("cache_{index}"), SessionInputValue::from(value)));
        }
        let mut outputs = self.step.run(inputs).map_err(failed)?;
        let encoded = take(&mut outputs, "encoded")?;
        let lengths = take(&mut outputs, "encoded_lengths")?;
        let position = take(&mut outputs, "next_position")?;
        let cache_valid = take(&mut outputs, "next_cache_valid")?;
        let mut cache = Vec::new();
        for index in 0..state.cache.len() {
            cache.push(take(&mut outputs, &format!("next_cache_{index}"))?);
        }

        let (shape, data) = encoded.try_extract_tensor::<f32>().map_err(failed)?;
        shaped("encoded", shape, data.len(), &[1, WIDTH, DYNAMIC])?;
        let (length_shape, length) = lengths.try_extract_tensor::<i64>().map_err(failed)?;
        shaped("encoded_lengths", length_shape, length.len(), &[1])?;
        let width = data.len() / WIDTH as usize;
        let valid = valid_frames(length, width, frames)?;
        let encoded = Encoded {
            data: data.to_vec(),
            width,
            valid,
        };

        *state = LaneState {
            frontend: next_frontend,
            cache,
            position,
            cache_valid,
        };
        Ok(encoded)
    }
}

impl Scorer for Model {
    fn predict(&mut self, label: i64, state: &Hidden) -> Result<Prediction, EngineError> {
        let Hidden { h, c } = state;
        let inputs = vec![
            owned("x", tensor(vec![1, 1], vec![label])?),
            owned("hi", tensor(vec![1, 1, HIDDEN], h.clone())?),
            owned("ci", tensor(vec![1, 1, HIDDEN], c.clone())?),
        ];
        let mut outputs = self.decoder.run(inputs).map_err(failed)?;
        let expected = [1, 1, HIDDEN];
        Ok(Prediction {
            dec: floats(&take(&mut outputs, "dec")?, "dec", &expected)?,
            hidden: Hidden {
                h: floats(&take(&mut outputs, "ho")?, "ho", &expected)?,
                c: floats(&take(&mut outputs, "co")?, "co", &expected)?,
            },
        })
    }

    fn best(&mut self, frame: &[f32], prediction: &Prediction) -> Result<usize, EngineError> {
        let inputs = vec![
            owned("enc", tensor(vec![1, WIDTH, 1], frame.to_vec())?),
            owned("dec", tensor(vec![1, HIDDEN, 1], prediction.dec.clone())?),
        ];
        let mut outputs = self.joint.run(inputs).map_err(failed)?;
        let scores = floats(&take(&mut outputs, "joint")?, "joint", &[1, 1, 1, CLASSES])?;
        Ok(largest(&scores))
    }
}

fn failed<R>(error: ort::Error<R>) -> EngineError {
    EngineError::Failed(error.to_string())
}

fn tensor<T>(shape: Vec<i64>, data: Vec<T>) -> Result<DynValue, EngineError>
where
    T: ort::value::PrimitiveTensorElementType + std::fmt::Debug + Clone + 'static,
{
    Ok(Tensor::from_array((shape, data))
        .map_err(failed)?
        .into_dyn())
}

fn zeros(shapes: &[Vec<i64>]) -> Result<Vec<DynValue>, EngineError> {
    let mut values = Vec::new();
    for shape in shapes {
        let Some(count) = elements(shape) else {
            return Err(EngineError::Failed(format!(
                "a state cannot have the shape {shape:?}"
            )));
        };
        values.push(tensor(shape.clone(), vec![0.0_f32; count])?);
    }
    Ok(values)
}

fn owned<'v>(name: &str, value: DynValue) -> (String, SessionInputValue<'v>) {
    (name.to_owned(), SessionInputValue::from(value))
}

fn take(outputs: &mut SessionOutputs<'_>, name: &str) -> Result<DynValue, EngineError> {
    let Some(value) = outputs.remove(name) else {
        return Err(EngineError::Failed(format!("no output {name}")));
    };
    Ok(value)
}

fn floats(value: &DynValue, name: &str, expected: &[i64]) -> Result<Vec<f32>, EngineError> {
    let (shape, data) = value.try_extract_tensor::<f32>().map_err(failed)?;
    shaped(name, shape, data.len(), expected)?;
    Ok(data.to_vec())
}

fn shaped(name: &str, shape: &[i64], count: usize, expected: &[i64]) -> Result<(), EngineError> {
    let exact = !shape.contains(&DYNAMIC) && fits(shape, expected);
    if !exact || elements(shape) != Some(count) {
        return Err(EngineError::Failed(format!(
            "output {name} has {count} values in the shape {shape:?} instead of {expected:?}"
        )));
    }
    Ok(())
}

fn valid_frames(lengths: &[i64], width: usize, frames: usize) -> Result<usize, EngineError> {
    let [length] = lengths else {
        return Err(EngineError::Failed(format!(
            "{} encoded lengths instead of 1",
            lengths.len()
        )));
    };
    let Ok(valid) = usize::try_from(*length) else {
        return Err(EngineError::Failed(format!(
            "an encoded length of {length}"
        )));
    };
    if valid > width || (frames == PACKET && valid != PACKET_ENCODED) {
        return Err(EngineError::Failed(format!(
            "{frames} mel frames gave {valid} encoded frames of {width}"
        )));
    }
    Ok(valid)
}

fn features(mel: &[f32], frames: usize) -> Result<Vec<f32>, EngineError> {
    let sound = (1..=PACKET).contains(&frames) && mel.len() >= frames * MELS;
    if !sound {
        return Err(EngineError::Failed(format!(
            "a packet of {frames} frames over {} mel values",
            mel.len()
        )));
    }
    let mut features = vec![0.0; MELS * PACKET];
    for (t, frame) in mel.as_chunks::<MELS>().0.iter().take(frames).enumerate() {
        for (m, value) in frame.iter().enumerate() {
            features[m * PACKET + t] = *value;
        }
    }
    Ok(features)
}

fn largest(scores: &[f32]) -> usize {
    let mut best = 0;
    let mut score = f32::NEG_INFINITY;
    for (class, value) in scores.iter().enumerate() {
        if *value > score {
            best = class;
            score = *value;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use serde_json::{Value, json};

    use super::*;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            static NUMBER: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "mimi-model-{}-{}",
                std::process::id(),
                NUMBER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).expect("a temporary directory");
            Self(path)
        }

        fn write(&self, manifest: &Value) {
            for name in FILES {
                fs::write(self.0.join(name), "four").expect("a file");
            }
            fs::write(self.0.join("manifest.json"), manifest.to_string()).expect("a manifest");
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sound() -> Value {
        let mut files = serde_json::Map::new();
        for name in FILES {
            files.insert(name.to_owned(), json!({ "bytes": 4 }));
        }
        json!({
            "format": 1,
            "frontend_states": vec![vec![1, 1, 2, 64]; FRONTEND_STATES],
            "states": vec![vec![1, 32, 768]; STEP_STATES],
            "files": files,
            "source": { "torch": "any" },
        })
    }

    fn refusal(manifest_of: &Value) -> ModelError {
        let directory = Directory::new();
        directory.write(manifest_of);
        manifest(&directory.0).expect_err("a refused manifest")
    }

    #[test]
    fn a_sound_directory_is_read() {
        let directory = Directory::new();
        directory.write(&sound());

        let manifest = manifest(&directory.0).expect("a sound directory");

        assert_eq!(manifest.states.len(), STEP_STATES);
        assert_eq!(manifest.files.len(), FILES.len());
    }

    #[test]
    fn an_empty_directory_has_no_manifest() {
        let directory = Directory::new();

        let error = manifest(&directory.0).expect_err("no manifest");

        let ModelError::Unreadable { path, message: _ } = error else {
            panic!("{error}");
        };
        assert_eq!(path, directory.0.join("manifest.json"));
    }

    #[test]
    fn another_format_is_refused() {
        let mut manifest = sound();
        manifest["format"] = json!(2);

        assert_eq!(refusal(&manifest), ModelError::Format(2));
    }

    #[test]
    fn a_sixth_file_is_refused() {
        let mut manifest = sound();
        manifest["files"]["more.onnx"] = json!({ "bytes": 4 });

        let error = refusal(&manifest);

        let ModelError::Files(names) = error else {
            panic!("{error}");
        };
        assert_eq!(names.len(), 6);
    }

    #[test]
    fn a_file_shorter_than_listed_is_refused() {
        let mut manifest = sound();
        manifest["files"][JOINT]["bytes"] = json!(5);

        let error = refusal(&manifest);

        let ModelError::Size {
            path: _,
            listed,
            found,
        } = error
        else {
            panic!("{error}");
        };
        assert_eq!((listed, found), (5, 4));
    }

    #[test]
    fn a_listed_file_that_is_absent_is_refused() {
        let directory = Directory::new();
        directory.write(&sound());
        fs::remove_file(directory.0.join(STEP)).expect("a removed file");

        let error = manifest(&directory.0).expect_err("a missing file");

        assert_eq!(error, ModelError::Missing(directory.0.join(STEP)));
    }

    #[test]
    fn a_state_shape_with_a_zero_is_refused() {
        let mut manifest = sound();
        manifest["states"][7] = json!([1, 0, 768]);

        assert_eq!(
            refusal(&manifest),
            ModelError::StateShape {
                list: "states",
                index: 7,
                shape: vec![1, 0, 768],
            }
        );
    }

    #[test]
    fn a_state_shape_of_two_dimensions_is_refused() {
        let mut manifest = sound();
        manifest["frontend_states"][0] = json!([1, 64]);

        assert_eq!(
            refusal(&manifest),
            ModelError::StateShape {
                list: "frontend_states",
                index: 0,
                shape: vec![1, 64],
            }
        );
    }

    #[test]
    fn another_number_of_states_is_refused() {
        let mut manifest = sound();
        manifest["states"] = json!([[1, 32, 768]]);

        assert_eq!(
            refusal(&manifest),
            ModelError::StateCount {
                list: "states",
                expected: STEP_STATES,
                found: 1,
            }
        );
    }

    #[test]
    fn a_model_directory_that_does_not_exist_is_its_own_error() {
        let directory = Directory::new();
        let missing = directory.0.join("gigaam-v4");

        let error = Model::open(&missing).expect_err("no directory");

        assert_eq!(error, ModelError::NoDirectory(missing));
    }

    #[test]
    fn a_file_that_is_not_a_graph_is_refused() {
        let directory = Directory::new();
        directory.write(&sound());

        let error = Model::open(&directory.0).expect_err("not a graph");

        let ModelError::Session { path, message: _ } = error else {
            panic!("{error}");
        };
        assert_eq!(path, directory.0.join(FRONTEND));
    }

    #[test]
    fn a_graph_with_other_ports_is_refused() {
        let echo = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/echo.onnx");
        let bytes = fs::metadata(&echo).expect("the echo graph").len();
        let mut manifest = sound();
        manifest["files"][FRONTEND]["bytes"] = json!(bytes);
        let directory = Directory::new();
        directory.write(&manifest);
        fs::copy(&echo, directory.0.join(FRONTEND)).expect("a copy");

        let error = Model::open(&directory.0).expect_err("other ports");

        let ModelError::Graph { file, source: _ } = error else {
            panic!("{error}");
        };
        assert_eq!(file, FRONTEND);
    }

    fn expected() -> Vec<Port> {
        vec![float("features", &[1, 64, DYNAMIC]), int("position", &[1])]
    }

    #[test]
    fn the_expected_ports_pass_in_any_order() {
        let found = [int("position", &[1]), float("features", &[1, 64, 8])];

        assert_eq!(check(&expected(), &found), Ok(()));
    }

    #[test]
    fn a_dynamic_dimension_of_the_graph_matches_any_value() {
        let found = [
            float("features", &[DYNAMIC, DYNAMIC, DYNAMIC]),
            int("position", &[DYNAMIC]),
        ];

        assert_eq!(check(&expected(), &found), Ok(()));
    }

    #[test]
    fn a_missing_port_is_refused() {
        let found = [float("features", &[1, 64, DYNAMIC])];

        assert_eq!(
            check(&expected(), &found),
            Err(ModelError::NoPort("position".to_owned()))
        );
    }

    #[test]
    fn a_wrong_element_type_is_refused() {
        let found = [
            float("features", &[1, 64, DYNAMIC]),
            float("position", &[1]),
        ];

        assert_eq!(
            check(&expected(), &found),
            Err(ModelError::PortType {
                name: "position".to_owned(),
                expected: Some(TensorElementType::Int64),
                found: Some(TensorElementType::Float32),
            })
        );
    }

    #[test]
    fn a_wrong_rank_or_fixed_dimension_is_refused() {
        for dims in [&[1, 64][..], &[1, 80, DYNAMIC]] {
            let found = [float("features", dims), int("position", &[1])];

            assert_eq!(
                check(&expected(), &found),
                Err(ModelError::PortShape {
                    name: "features".to_owned(),
                    expected: vec![1, 64, DYNAMIC],
                    found: dims.to_vec(),
                })
            );
        }
    }

    #[test]
    fn a_port_the_table_does_not_name_is_refused() {
        let mut found = expected();
        found.push(int("extra", &[1]));

        assert_eq!(
            check(&expected(), &found),
            Err(ModelError::UnknownPort("extra".to_owned()))
        );
    }

    #[test]
    fn a_packet_is_laid_out_filter_by_filter_and_padded() {
        let mut mel = Vec::new();
        for value in 0..2 * MELS {
            mel.push(value as f32);
        }

        let features = features(&mel, 2).expect("two frames");

        assert_eq!(features.len(), MELS * PACKET);
        assert_eq!(features[..3], [0.0, 64.0, 0.0]);
        assert_eq!(features[PACKET..PACKET + 3], [1.0, 65.0, 0.0]);
    }

    #[test]
    fn a_packet_outside_its_limits_is_refused() {
        let mel = vec![0.0; (PACKET + 1) * MELS];

        assert!(features(&mel, 0).is_err());
        assert!(features(&mel, PACKET + 1).is_err());
        assert!(features(&mel[..MELS], 2).is_err());
    }

    #[test]
    fn a_whole_packet_must_give_sixteen_frames() {
        assert_eq!(valid_frames(&[16], 16, PACKET).ok(), Some(16));
        assert_eq!(valid_frames(&[10], 16, 40).ok(), Some(10));
        assert!(valid_frames(&[15], 16, PACKET).is_err());
        assert!(valid_frames(&[17], 16, 40).is_err());
        assert!(valid_frames(&[-1], 16, 40).is_err());
        assert!(valid_frames(&[], 16, 40).is_err());
    }

    #[test]
    fn an_output_of_another_shape_or_count_is_refused() {
        assert!(shaped("joint", &[1, 1, 1, 1025], 1025, &[1, 1, 1, CLASSES]).is_ok());
        assert!(shaped("joint", &[1, 1, 1, 1024], 1024, &[1, 1, 1, CLASSES]).is_err());
        assert!(shaped("dec", &[1, 1, 320], 319, &[1, 1, HIDDEN]).is_err());
        assert!(shaped("encoded", &[1, 768, 0], 0, &[1, WIDTH, DYNAMIC]).is_err());
    }

    #[test]
    fn the_first_of_equal_scores_wins() {
        assert_eq!(largest(&[-2.0, 3.0, 1.0, 3.0]), 1);
    }

    #[test]
    fn an_output_goes_back_in_by_its_name() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/echo.onnx");
        let environment = environment().expect("the runtime");
        let mut echo = session(environment, &path).expect("the echo graph");
        let first = tensor(vec![1, 3], vec![1.0_f32, 2.0, 3.0]).expect("a tensor");

        let mut outputs = echo.run(vec![owned("a", first)]).expect("the first run");
        let next = take(&mut outputs, "next_a").expect("next_a");
        drop(outputs);
        let mut outputs = echo.run(vec![owned("a", next)]).expect("the second run");
        let last = take(&mut outputs, "next_a").expect("next_a");

        let values = floats(&last, "next_a", &[1, 3]).expect("three values");
        assert_eq!(values, [3.0, 4.0, 5.0]);
    }
}
