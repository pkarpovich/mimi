/// NAME is the word the configuration directory, the lock, the logs and the aggregate device carry.
#[cfg(not(feature = "preview"))]
pub const NAME: &str = "mimi";
#[cfg(feature = "preview")]
pub const NAME: &str = "mimi-preview";

/// IDENTIFIER is the bundle identifier, which is also the launchd label.
#[cfg(not(feature = "preview"))]
pub const IDENTIFIER: &str = "dev.pkarpovich.mimi";
#[cfg(feature = "preview")]
pub const IDENTIFIER: &str = "dev.pkarpovich.mimi.preview";
