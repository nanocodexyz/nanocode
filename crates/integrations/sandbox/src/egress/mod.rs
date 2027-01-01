mod address;
mod proxy;
mod redact;
pub mod sim;
mod tls;
mod wire;

pub use address::{
    Addresses, Cidr, Holder, NotCidr, SPECIAL, host_matches, is_public, reachable, tailnet_host,
    valid_pattern,
};
pub use nanocode_sync::pipe;
pub use proxy::{
    Allowlist, Authority, Caching, Dial, Dialing, Egress, Failure, Fixed, Identity, Limits, Proxy,
    Reach, Reporting, Resolving, Rules, Slot, Texts, Upstream, chain,
};
pub use redact::{Injecting, Masker, Redactions, mask, masks, substitute};
pub use tls::{BadCa, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair, Leaves, Lifetime, Tls};
pub use wire::{
    Ca, Called, Calls, Credential, EXACT_PATH, Grant, Report, Secret, binds, framing,
    normalize_hosts, path_reached, valid_header, valid_host, valid_path,
};
