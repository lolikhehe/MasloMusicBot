pub mod acoustid;
pub mod external;
pub mod feed;
pub mod http;
pub mod listenbrainz;
pub mod lyrics;
pub mod metadata;
pub mod url;
pub mod ytdlp;

pub use external::{AlbumFacts, ExternalResolver};
pub use listenbrainz::ListenBrainzClient;
pub use metadata::{AlbumDossier, MetadataClient};
pub use url::{ParsedInput, key_from_input, parse_input};
pub use ytdlp::YtDlp;
