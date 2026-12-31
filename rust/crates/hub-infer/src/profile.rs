//! The models that are downloaded whole: which files of which revision, and their hashes.

use std::path::{Path, PathBuf};

use hub_memory::ai::NATIVE_EMBEDDING_MODEL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Text,
    Vision,
    Audio,
    Speech,
    SpeechSmall,
}

pub struct File {
    pub name: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// The folder of everything that is downloaded, from the one of the memory. Earlier versions left
/// it one level deeper than it seems, and what they downloaded is used.
pub fn models(memory: &Path) -> PathBuf {
    memory.join("memory").join("models")
}

const GEMMA: Model = Model {
    id: NATIVE_EMBEDDING_MODEL,
    repository: "onnx-community/embeddinggemma-2-ONNX",
    revision: "daa72c51243991dfcaf9f9137d2c573d8f7790c0",
};

#[derive(Clone, Copy)]
pub struct Model {
    /// Its folder. It says the precision too: what two models give is never compared.
    pub id: &'static str,
    pub repository: &'static str,
    pub revision: &'static str,
}

impl Profile {
    pub fn model(self) -> Model {
        match self {
            Self::Text | Self::Vision | Self::Audio => GEMMA,
            Self::Speech => Model {
                id: "whisper-base-q8-v1",
                repository: "onnx-community/whisper-base",
                revision: "1846881b6b3a3024392c1eea3ad983695bc23925",
            },
            Self::SpeechSmall => Model {
                id: "whisper-small-q8-v1",
                repository: "onnx-community/whisper-small",
                revision: "36050c46d777d46dc4b5f43f6d90574fc38f8732",
            },
        }
    }

    pub fn files(self) -> impl Iterator<Item = &'static File> {
        let (shared, own) = match self {
            Self::Text => (TEXT, &[][..]),
            Self::Vision => (TEXT, VISION),
            Self::Audio => (TEXT, AUDIO),
            Self::Speech => (&[][..], SPEECH),
            Self::SpeechSmall => (&[][..], SPEECH_SMALL),
        };
        shared.iter().chain(own)
    }

    /// What only 1.0.x reads, which takes the model as whole without them: they are downloaded for
    /// whoever goes back to it, and nothing here needs them.
    pub fn companions(self) -> &'static [File] {
        match self {
            Self::Vision | Self::Audio => PROCESSOR,
            _ => &[],
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Vision => "vision",
            Self::Audio => "audio",
            Self::Speech => "speech",
            Self::SpeechSmall => "speech_small",
        }
    }

    pub fn is_speech(self) -> bool {
        matches!(self, Self::Speech | Self::SpeechSmall)
    }

    pub fn cache(self, memory: &Path) -> PathBuf {
        models(memory).join(self.model().id)
    }

    /// Where its files are in `cache`.
    pub fn folder(self, cache: &Path) -> PathBuf {
        let model = self.model();
        // Joined piece by piece: the repository has a bar.
        let repository = model.repository.split('/');
        repository
            .fold(cache.to_owned(), |path, piece| path.join(piece))
            .join(model.revision)
    }
}

const TEXT: &[File] = &[
    File {
        name: "config.json",
        bytes: 5_031,
        sha256: "8d011bfe08b5e345bbe0b81e5c6fd02c381920b345b986047bc2a33ce7b90d1d",
    },
    File {
        name: "tokenizer.json",
        bytes: 32_170_510,
        sha256: "4d777ef5bdc1aa36227abdfb77c3e49e7b9c892d16e1b6bda41c393504828be4",
    },
    File {
        name: "tokenizer_config.json",
        bytes: 1_599,
        sha256: "17bd5d6e9364ca49a534e1502076593317c298d4a663623091ed45388f004874",
    },
    File {
        name: "onnx/model_quantized.onnx",
        bytes: 495_165,
        sha256: "d06edd601f851c633a2519304cbeb8dc6170d7ceb61b436625c17fb9b6e74953",
    },
    File {
        name: "onnx/model_quantized.onnx_data",
        bytes: 313_724_928,
        sha256: "278a7ff1248c3618e4bd11a607fc54f7bdc7778854230f3956d3f86bd9db4f3b",
    },
];
const VISION: &[File] = &[
    File {
        name: "processor_config.json",
        bytes: 1_788,
        sha256: "168f6a08522f3ce5dea596d94d003af2fd691742d4f41fe1f9d8cce76bfbf69c",
    },
    File {
        name: "onnx/vision_encoder_quantized.onnx",
        bytes: 162_495,
        sha256: "bb0de2df53a2448a32dc7908a187c168c8afd514d4d6f674f7f46024875fa4e3",
    },
    File {
        name: "onnx/vision_encoder_quantized.onnx_data",
        bytes: 195_228_672,
        sha256: "3dabd69c0a36e9a8771ad82030dde74daa5a0e02b7047a5d3f3382b1137bab89",
    },
];
const AUDIO: &[File] = &[
    File {
        name: "processor_config.json",
        bytes: 1_788,
        sha256: "168f6a08522f3ce5dea596d94d003af2fd691742d4f41fe1f9d8cce76bfbf69c",
    },
    File {
        name: "onnx/audio_encoder_quantized.onnx",
        bytes: 249_330,
        sha256: "04a9a9094ba76fb169e4c69be45a4b621580188654d6be59eab860eadcd42d3c",
    },
    File {
        name: "onnx/audio_encoder_quantized.onnx_data",
        bytes: 340_058_624,
        sha256: "aa6361d898e1f1d6303f8dd2b5fabf4fd3629e15fd709e9cb06ac5cb9416a030",
    },
];
const PROCESSOR: &[File] = &[
    File {
        name: "preprocessor_config.json",
        bytes: 560,
        sha256: "9344893f8d0573a46ebb2ca54c03f56d044cea194c8dcfb1f4d652240ac21daa",
    },
    File {
        name: "chat_template.jinja",
        bytes: 1_016,
        sha256: "4b852efc0b9960283e735363331e6f325b33bc74bdbaa076f595bc4e9b94d85e",
    },
];
const SPEECH: &[File] = &[
    File {
        name: "config.json",
        bytes: 2_243,
        sha256: "f4d0608f7d918166da7edb3e188de5ef1bfe70d9802e785d271fd88111e9cf4b",
    },
    File {
        name: "generation_config.json",
        bytes: 3_832,
        sha256: "61070cf8de25b1e9256e8e102ded49d8d24a8369ed36ef84fdf21549e68125a0",
    },
    File {
        name: "preprocessor_config.json",
        bytes: 339,
        sha256: "a6a76d28c93edb273669eb9e0b0636a2bddbb1272c3261e47b7ca6dfdbac1b8d",
    },
    File {
        name: "tokenizer.json",
        bytes: 2_480_466,
        sha256: "27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566",
    },
    File {
        name: "tokenizer_config.json",
        bytes: 282_682,
        sha256: "2e036e4dbacfdeb7242c7d4ec4149f4a16e86026048f94d1637e3a8ee9c6a573",
    },
    File {
        name: "onnx/encoder_model_quantized.onnx",
        bytes: 23_201_314,
        sha256: "5862993336bf33acd23736071aae2b32261d3b1b2f37780194460d4ef974dd46",
    },
    File {
        name: "onnx/decoder_model_merged_quantized.onnx",
        bytes: 53_693_315,
        sha256: "fa3ef9902734ce5ae6f9ef2bdb2ba9a6c4b5785b09f4f420ce036573dc9d090b",
    },
];
const SPEECH_SMALL: &[File] = &[
    File {
        name: "config.json",
        bytes: 2_227,
        sha256: "457854d452f17661e197d74aee12b8e74fb75ba30ebfaa7426d0d61ea1e08a18",
    },
    File {
        name: "generation_config.json",
        bytes: 3_893,
        sha256: "f538b28220c6a6d6f1af1458d4141cacb4ef4963df3de98a19490440c412ddf0",
    },
    File {
        name: "preprocessor_config.json",
        bytes: 339,
        sha256: "a6a76d28c93edb273669eb9e0b0636a2bddbb1272c3261e47b7ca6dfdbac1b8d",
    },
    File {
        name: "tokenizer.json",
        bytes: 2_480_466,
        sha256: "27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566",
    },
    File {
        name: "tokenizer_config.json",
        bytes: 282_683,
        sha256: "2a4c4281cf9f51ac6ccc406fdc711a087afe6530f671fa7b80953edc498275ce",
    },
    File {
        name: "onnx/encoder_model_quantized.onnx",
        bytes: 92_326_160,
        sha256: "a43a83f3c5361cd591cfa7c36f14b43cf7cb22f47a415cc14a8d557be800fa92",
    },
    File {
        name: "onnx/decoder_model_merged_quantized.onnx",
        bytes: 156_750_845,
        sha256: "ec07c3cbb64172c39791e26ee870a65ac22b458c36722bfe2776b3dbf741e0c9",
    },
];
