//! Protobuf decoding for captured WebSocket frames: schema-free wire view, `.proto`
//! loading, opcode-prefixed frames, auto-decode rules.

pub mod json;
pub mod opcode;
pub mod registry;
pub mod schema;
pub mod session;
pub mod wire;

pub use opcode::PrefixMode;
pub use registry::{
    Binding, Choice, ConnInfo, Decoded, DecoderRegistry, Match, Profile, ProfileId, RegistryConfig,
    Resolution,
};
pub use schema::{LoadReport, SchemaSet};
pub use session::{
    AutoRule, Config, Direction, Outcome, ProtoSession, Settings, Status, TypeSource,
};
