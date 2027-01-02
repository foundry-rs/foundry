//! EVM hardfork definitions for Foundry.
//!
//! Provides [`FoundryHardfork`], a unified enum over Ethereum, Optimism, Tempo, Monad, and Arc
//! hardforks with `FromStr`/`Serialize`/`Deserialize` support for CLI and config usage.

use alloy_chains::{Chain, NamedChain};
use alloy_rpc_types::BlockNumberOrTag;
use evm2::SpecId;
use foundry_compilers::artifacts::EvmVersion;
use serde::{Deserialize, Serialize};
use std::{
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(feature = "optimism")]
use op_evm2::OpSpecId;

pub use alloy_hardforks::EthereumHardfork;
pub use tempo_hardfork::TempoHardfork;

#[cfg(feature = "base")]
pub use base_common_genesis::BaseUpgrade;
#[cfg(feature = "base")]
pub use base_evm2::BaseSpecId;

#[cfg(feature = "monad")]
pub use monad_evm2::MonadHardfork;

#[cfg(feature = "arc")]
pub use arc_evm2::{ArcHardfork, ArcSpecId};

#[cfg(feature = "optimism")]
pub use alloy_op_hardforks::OpHardfork;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(into = "String")]
pub enum FoundryHardfork {
    Ethereum(EthereumHardfork),
    #[cfg(feature = "optimism")]
    Optimism(OpHardfork),
    #[cfg(feature = "base")]
    Base(BaseUpgrade),
    Tempo(TempoHardfork),
    #[cfg(feature = "monad")]
    Monad(MonadHardfork),
    #[cfg(feature = "arc")]
    Arc(ArcSpecId),
}

impl From<FoundryHardfork> for String {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Ethereum(h) => format!("{h}"),
            #[cfg(feature = "optimism")]
            FoundryHardfork::Optimism(h) => format!("optimism:{h}"),
            #[cfg(feature = "base")]
            FoundryHardfork::Base(h) => format!("base:{h}"),
            FoundryHardfork::Tempo(h) => format!("tempo:{h}"),
            #[cfg(feature = "monad")]
            FoundryHardfork::Monad(h) => format!("monad:{h}"),
            #[cfg(feature = "arc")]
            FoundryHardfork::Arc(h) => format!("arc:{h}"),
        }
    }
}

impl<'de> Deserialize<'de> for FoundryHardfork {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::from_str(&s).map_err(serde::de::Error::custom)
    }
}

impl FromStr for FoundryHardfork {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let raw = s.trim();

        let Some((ns, fork_raw)) = raw.split_once(':') else {
            return EthereumHardfork::from_str(raw)
                .map(Self::Ethereum)
                .map_err(|_| unknown_ethereum_hardfork(raw));
        };

        let ns = ns.trim().to_ascii_lowercase();
        let fork = fork_raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");

        match ns.as_str() {
            "eth" | "ethereum" => EthereumHardfork::from_str(&fork)
                .map(Self::Ethereum)
                .map_err(|_| unknown_ethereum_hardfork(fork_raw)),

            #[cfg(feature = "optimism")]
            "op" | "optimism" => OpHardfork::from_str(&fork)
                .map(Self::Optimism)
                .map_err(|_| format!("unknown optimism hardfork '{fork_raw}'")),
            #[cfg(not(feature = "optimism"))]
            "op" | "optimism" => {
                Err(format!("hardfork namespace '{ns}' requires the `optimism` feature"))
            }

            #[cfg(feature = "base")]
            "base" => BaseUpgrade::from_str(&fork)
                .map(Self::Base)
                .map_err(|_| format!("unknown base hardfork '{fork_raw}'")),
            #[cfg(not(feature = "base"))]
            "base" => Err(format!("hardfork namespace '{ns}' requires the `base` feature")),

            "t" | "tempo" => TempoHardfork::from_str(&fork)
                .map(Self::Tempo)
                .map_err(|_| format!("unknown tempo hardfork '{fork_raw}'")),

            #[cfg(feature = "monad")]
            "m" | "monad" => MonadHardfork::from_str(&fork)
                .map(Self::Monad)
                .map_err(|_| format!("unknown monad hardfork '{fork_raw}'")),
            #[cfg(not(feature = "monad"))]
            "m" | "monad" => Err(format!("hardfork namespace '{ns}' requires the `monad` feature")),

            #[cfg(feature = "arc")]
            "arc" => ArcSpecId::from_str(&fork)
                .map(Self::Arc)
                .map_err(|_| format!("unknown arc hardfork '{fork_raw}'")),
            #[cfg(not(feature = "arc"))]
            "arc" => Err(format!("hardfork namespace '{ns}' requires the `arc` feature")),

            _ => Err(format!("unknown hardfork namespace '{ns}'")),
        }
    }
}

/// Formats an unknown Ethereum hardfork error, suggesting the namespaced form when `name` is a
/// hardfork of another network.
fn unknown_ethereum_hardfork(name: &str) -> String {
    let name = name.trim();
    let fork = name.to_ascii_lowercase().replace(['-', ' '], "_");
    let namespaces = [
        ("tempo", TempoHardfork::from_str(&fork).is_ok()),
        #[cfg(feature = "optimism")]
        ("optimism", OpHardfork::from_str(&fork).is_ok()),
        #[cfg(feature = "base")]
        ("base", BaseUpgrade::from_str(&fork).is_ok()),
        #[cfg(feature = "monad")]
        ("monad", MonadHardfork::from_str(&fork).is_ok()),
    ];
    match namespaces.iter().find(|(_, matches)| *matches) {
        Some((ns, _)) => format!("unknown ethereum hardfork '{name}'; did you mean '{ns}:{name}'?"),
        None => format!("unknown ethereum hardfork '{name}'"),
    }
}

impl FoundryHardfork {
    pub const fn ethereum(h: EthereumHardfork) -> Self {
        Self::Ethereum(h)
    }

    #[cfg(feature = "optimism")]
    pub const fn optimism(h: OpHardfork) -> Self {
        Self::Optimism(h)
    }

    #[cfg(feature = "base")]
    pub const fn base(h: BaseUpgrade) -> Self {
        Self::Base(h)
    }

    pub const fn tempo(h: TempoHardfork) -> Self {
        Self::Tempo(h)
    }

    #[cfg(feature = "monad")]
    pub const fn monad(h: MonadHardfork) -> Self {
        Self::Monad(h)
    }

    #[cfg(feature = "arc")]
    pub const fn arc(h: ArcHardfork) -> Self {
        Self::Arc(ArcSpecId::new(Some(h), h.eth_spec()))
    }

    /// Returns the hardfork name without a network namespace prefix.
    pub fn name(&self) -> String {
        match self {
            Self::Ethereum(h) => format!("{h}"),
            #[cfg(feature = "optimism")]
            Self::Optimism(h) => format!("{h}"),
            #[cfg(feature = "base")]
            Self::Base(h) => format!("{h}"),
            Self::Tempo(h) => format!("{h}"),
            #[cfg(feature = "monad")]
            Self::Monad(h) => format!("{h}"),
            #[cfg(feature = "arc")]
            Self::Arc(h) => format!("{h}"),
        }
    }

    /// Returns the network namespace for this hardfork, or `None` for plain Ethereum.
    ///
    /// Mirrors the namespace prefix used in the `"network:hardfork"` serialization format.
    pub const fn namespace(&self) -> Option<&'static str> {
        match self {
            Self::Ethereum(_) => None,
            #[cfg(feature = "optimism")]
            Self::Optimism(_) => Some("optimism"),
            #[cfg(feature = "base")]
            Self::Base(_) => Some("base"),
            Self::Tempo(_) => Some("tempo"),
            #[cfg(feature = "monad")]
            Self::Monad(_) => Some("monad"),
            #[cfg(feature = "arc")]
            Self::Arc(_) => Some("arc"),
        }
    }

    /// Auto-detect the active hardfork for a given chain at a specific timestamp.
    ///
    /// Tries Ethereum, then Optimism, Tempo, Monad, and Arc. Returns `None` for unknown chains.
    pub fn from_chain_and_timestamp(chain_id: u64, timestamp: u64) -> Option<Self> {
        let chain = Chain::from_id(chain_id);
        if let Some(fork) = ethereum_hardfork_at(chain, timestamp) {
            return Some(Self::Ethereum(fork));
        }
        #[cfg(feature = "base")]
        if let Some(fork) = BaseUpgrade::from_chain_and_timestamp(chain_id, timestamp) {
            return Some(Self::Base(fork));
        }
        #[cfg(feature = "optimism")]
        if let Some(fork) = op_hardfork_at(chain, timestamp) {
            return Some(Self::Optimism(fork));
        }
        if let Some(fork) = TempoHardfork::from_chain_and_timestamp(chain_id, timestamp) {
            return Some(Self::Tempo(fork));
        }
        #[cfg(feature = "monad")]
        if let Some(fork) = MonadHardfork::from_chain_and_timestamp(chain_id, timestamp) {
            return Some(Self::Monad(fork));
        }
        #[cfg(feature = "arc")]
        if let Some(spec) = arc_evm2::arc_spec_at_timestamp(chain_id, timestamp) {
            return Some(spec.into());
        }
        None
    }
}

impl From<EthereumHardfork> for FoundryHardfork {
    fn from(value: EthereumHardfork) -> Self {
        Self::Ethereum(value)
    }
}

impl From<FoundryHardfork> for EthereumHardfork {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Ethereum(hardfork) => hardfork,
            _ => Self::default(),
        }
    }
}

#[cfg(feature = "optimism")]
impl From<OpHardfork> for FoundryHardfork {
    fn from(value: OpHardfork) -> Self {
        Self::Optimism(value)
    }
}

#[cfg(feature = "optimism")]
impl From<FoundryHardfork> for OpHardfork {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Optimism(hardfork) => hardfork,
            _ => Self::default(),
        }
    }
}

#[cfg(feature = "base")]
impl From<BaseUpgrade> for FoundryHardfork {
    fn from(value: BaseUpgrade) -> Self {
        Self::Base(value)
    }
}

#[cfg(feature = "base")]
impl From<FoundryHardfork> for BaseUpgrade {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Base(upgrade) => upgrade,
            _ => Self::default(),
        }
    }
}

#[cfg(feature = "base")]
impl From<FoundryHardfork> for BaseSpecId {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Base(upgrade) => Self::new(upgrade),
            _ => Self::default(),
        }
    }
}

impl From<TempoHardfork> for FoundryHardfork {
    fn from(value: TempoHardfork) -> Self {
        Self::Tempo(value)
    }
}

impl From<FoundryHardfork> for TempoHardfork {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Tempo(hardfork) => hardfork,
            _ => Self::default(),
        }
    }
}

#[cfg(feature = "monad")]
impl From<MonadHardfork> for FoundryHardfork {
    fn from(value: MonadHardfork) -> Self {
        Self::Monad(value)
    }
}

#[cfg(feature = "monad")]
impl From<FoundryHardfork> for MonadHardfork {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Monad(hardfork) => hardfork,
            _ => Self::default(),
        }
    }
}

#[cfg(feature = "arc")]
impl From<ArcHardfork> for FoundryHardfork {
    fn from(value: ArcHardfork) -> Self {
        Self::arc(value)
    }
}

#[cfg(feature = "arc")]
impl From<ArcSpecId> for FoundryHardfork {
    fn from(spec: ArcSpecId) -> Self {
        // Before Zero3, testnet runs Zero3's rules.
        if spec.hardfork().is_none() { Self::arc(ArcHardfork::Zero3) } else { Self::Arc(spec) }
    }
}

#[cfg(feature = "arc")]
impl From<FoundryHardfork> for ArcHardfork {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Arc(spec) => spec.hardfork().unwrap_or(ArcHardfork::Zero3),
            _ => Self::default(),
        }
    }
}

#[cfg(feature = "arc")]
impl From<FoundryHardfork> for ArcSpecId {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Arc(spec) => spec,
            _ => Self::default(),
        }
    }
}

impl From<FoundryHardfork> for SpecId {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Ethereum(hardfork) => spec_id_from_ethereum_hardfork(hardfork),
            #[cfg(feature = "optimism")]
            FoundryHardfork::Optimism(hardfork) => eth_spec_id_from_optimism_hardfork(hardfork),
            #[cfg(feature = "base")]
            FoundryHardfork::Base(hardfork) => BaseSpecId::new(hardfork).into_eth_spec(),
            FoundryHardfork::Tempo(hardfork) => spec_id_from_tempo_hardfork(hardfork),
            #[cfg(feature = "monad")]
            FoundryHardfork::Monad(hardfork) => hardfork.into(),
            #[cfg(feature = "arc")]
            FoundryHardfork::Arc(hardfork) => hardfork.eth_spec(),
        }
    }
}

#[cfg(feature = "optimism")]
impl From<FoundryHardfork> for OpSpecId {
    fn from(fork: FoundryHardfork) -> Self {
        match fork {
            FoundryHardfork::Optimism(hardfork) => spec_id_from_optimism_hardfork(hardfork),
            _ => Self::default(),
        }
    }
}

/// Map an `EthereumHardfork` enum into its corresponding `SpecId`.
pub fn spec_id_from_ethereum_hardfork(hardfork: EthereumHardfork) -> SpecId {
    match hardfork {
        EthereumHardfork::Frontier => SpecId::FRONTIER,
        EthereumHardfork::Homestead => SpecId::HOMESTEAD,
        EthereumHardfork::Dao => SpecId::HOMESTEAD,
        EthereumHardfork::Tangerine => SpecId::TANGERINE,
        EthereumHardfork::SpuriousDragon => SpecId::SPURIOUS_DRAGON,
        EthereumHardfork::Byzantium => SpecId::BYZANTIUM,
        EthereumHardfork::Constantinople => SpecId::PETERSBURG,
        EthereumHardfork::Petersburg => SpecId::PETERSBURG,
        EthereumHardfork::Istanbul => SpecId::ISTANBUL,
        EthereumHardfork::MuirGlacier => SpecId::ISTANBUL,
        EthereumHardfork::Berlin => SpecId::BERLIN,
        EthereumHardfork::London => SpecId::LONDON,
        EthereumHardfork::ArrowGlacier => SpecId::LONDON,
        EthereumHardfork::GrayGlacier => SpecId::LONDON,
        EthereumHardfork::Paris => SpecId::MERGE,
        EthereumHardfork::Shanghai => SpecId::SHANGHAI,
        EthereumHardfork::Cancun => SpecId::CANCUN,
        EthereumHardfork::Prague => SpecId::PRAGUE,
        EthereumHardfork::Osaka => SpecId::OSAKA,
        EthereumHardfork::Bpo1
        | EthereumHardfork::Bpo2
        | EthereumHardfork::Bpo3
        | EthereumHardfork::Bpo4
        | EthereumHardfork::Bpo5 => SpecId::OSAKA,
        EthereumHardfork::Amsterdam => SpecId::AMSTERDAM,
        f => unreachable!("unimplemented {}", f),
    }
}

/// Map an `OptimismHardfork` enum into its corresponding `OpSpecId`.
#[cfg(feature = "optimism")]
pub fn spec_id_from_optimism_hardfork(hardfork: OpHardfork) -> OpSpecId {
    match hardfork {
        OpHardfork::Bedrock => OpSpecId::BEDROCK,
        OpHardfork::Regolith => OpSpecId::REGOLITH,
        OpHardfork::Canyon => OpSpecId::CANYON,
        OpHardfork::Ecotone => OpSpecId::ECOTONE,
        OpHardfork::Fjord => OpSpecId::FJORD,
        OpHardfork::Granite => OpSpecId::GRANITE,
        OpHardfork::Holocene => OpSpecId::HOLOCENE,
        OpHardfork::Isthmus => OpSpecId::ISTHMUS,
        OpHardfork::Jovian => OpSpecId::JOVIAN,
        OpHardfork::Karst => OpSpecId::KARST,
        OpHardfork::Lagoon => OpSpecId::LAGOON,
        f => unreachable!("unimplemented {}", f),
    }
}

/// Map an `OptimismHardfork` enum into its corresponding Ethereum `SpecId`.
#[cfg(feature = "optimism")]
pub fn eth_spec_id_from_optimism_hardfork(hardfork: OpHardfork) -> SpecId {
    match hardfork {
        OpHardfork::Bedrock | OpHardfork::Regolith => SpecId::MERGE,
        OpHardfork::Canyon => SpecId::SHANGHAI,
        OpHardfork::Ecotone | OpHardfork::Fjord | OpHardfork::Granite | OpHardfork::Holocene => {
            SpecId::CANCUN
        }
        OpHardfork::Isthmus | OpHardfork::Jovian => SpecId::PRAGUE,
        OpHardfork::Karst | OpHardfork::Lagoon => SpecId::OSAKA,
        f => unreachable!("unimplemented {}", f),
    }
}

/// Map a `TempoHardfork` enum into its corresponding Ethereum `SpecId`.
pub const fn spec_id_from_tempo_hardfork(_: TempoHardfork) -> SpecId {
    SpecId::OSAKA
}

/// Trait for converting an [`EvmVersion`] into a network-specific spec type.
pub trait FromEvmVersion: From<FoundryHardfork> {
    fn from_evm_version(version: EvmVersion) -> Self;
}

/// Conversion, hardfork scheduling, and trace metadata for a concrete execution spec.
pub trait ExecutionSpec: FromEvmVersion {
    // Returns the user-facing name for the active execution spec.
    fn evm_version_name(&self) -> String;

    // Parses an unnamespaced hardfork name for the active network.
    fn from_network_hardfork(_: &str) -> Option<Self> {
        None
    }

    // Converts a namespaced Foundry hardfork if it belongs to this spec family.
    fn from_foundry_hardfork(hardfork: FoundryHardfork) -> Option<Self>;

    /// Returns this family's hardfork at a historical source-chain timestamp.
    /// Unknown source chains return `None`; this never discovers another execution family.
    fn historical_hardfork(chain_id: u64, timestamp: u64) -> Option<FoundryHardfork> {
        FoundryHardfork::from_chain_and_timestamp(chain_id, timestamp)
            .filter(|&hardfork| Self::from_foundry_hardfork(hardfork).is_some())
    }

    /// Resolves a local fork's hardfork from compatible endpoint metadata or its source schedule.
    /// Ethereum overrides this to retain the configured EVM version for local forks.
    fn fork_hardfork(
        chain_id: u64,
        timestamp: u64,
        endpoint_hardfork: Option<FoundryHardfork>,
    ) -> Option<FoundryHardfork> {
        endpoint_hardfork
            .filter(|&hardfork| Self::from_foundry_hardfork(hardfork).is_some())
            .or_else(|| Self::historical_hardfork(chain_id, timestamp))
    }

    /// Resolves the hardfork of a script fork, whose transactions are sent to the source chain.
    /// Ethereum overrides this to follow the source chain when it is ahead of `configured`.
    fn script_fork_hardfork(
        chain_id: u64,
        timestamp: u64,
        endpoint_hardfork: Option<FoundryHardfork>,
        _configured: Self,
    ) -> Option<FoundryHardfork> {
        Self::fork_hardfork(chain_id, timestamp, endpoint_hardfork)
    }

    /// Returns exact metadata for a directly selected spec, when the family requires it.
    /// Ethereum and Optimism retain their existing absence of metadata for direct spec overrides.
    fn reported_hardfork(self) -> Option<FoundryHardfork> {
        None
    }
}

impl FromEvmVersion for SpecId {
    fn from_evm_version(version: EvmVersion) -> Self {
        match version {
            EvmVersion::Homestead => Self::HOMESTEAD,
            EvmVersion::TangerineWhistle => Self::TANGERINE,
            EvmVersion::SpuriousDragon => Self::SPURIOUS_DRAGON,
            EvmVersion::Byzantium => Self::BYZANTIUM,
            EvmVersion::Constantinople => Self::PETERSBURG,
            EvmVersion::Petersburg => Self::PETERSBURG,
            EvmVersion::Istanbul => Self::ISTANBUL,
            EvmVersion::Berlin => Self::BERLIN,
            EvmVersion::London => Self::LONDON,
            EvmVersion::Paris => Self::MERGE,
            EvmVersion::Shanghai => Self::SHANGHAI,
            EvmVersion::Cancun => Self::CANCUN,
            EvmVersion::Prague => Self::PRAGUE,
            EvmVersion::Osaka => Self::OSAKA,
            EvmVersion::Amsterdam => Self::AMSTERDAM,
        }
    }
}

impl ExecutionSpec for SpecId {
    // Returns the user-facing name for the active execution spec.
    fn evm_version_name(&self) -> String {
        let name = match self {
            Self::FRONTIER => "Frontier",
            Self::HOMESTEAD => "Homestead",
            Self::TANGERINE => "Tangerine",
            Self::SPURIOUS_DRAGON => "Spurious",
            Self::BYZANTIUM => "Byzantium",
            Self::PETERSBURG => "Petersburg",
            Self::ISTANBUL => "Istanbul",
            Self::BERLIN => "Berlin",
            Self::LONDON => "London",
            Self::MERGE => "Merge",
            Self::SHANGHAI => "Shanghai",
            Self::CANCUN => "Cancun",
            Self::PRAGUE => "Prague",
            Self::OSAKA => "Osaka",
            Self::AMSTERDAM => "Amsterdam",
            spec => return format!("{spec:?}"),
        };
        name.to_string()
    }

    // Parses an unnamespaced Ethereum hardfork name.
    fn from_network_hardfork(hardfork: &str) -> Option<Self> {
        EthereumHardfork::from_str(hardfork).ok().map(spec_id_from_ethereum_hardfork)
    }

    // Converts only Ethereum namespaced hardforks to an Ethereum spec.
    fn from_foundry_hardfork(hardfork: FoundryHardfork) -> Option<Self> {
        match hardfork {
            FoundryHardfork::Ethereum(hardfork) => Some(spec_id_from_ethereum_hardfork(hardfork)),
            _ => None,
        }
    }

    fn fork_hardfork(
        _chain_id: u64,
        _timestamp: u64,
        _endpoint_hardfork: Option<FoundryHardfork>,
    ) -> Option<FoundryHardfork> {
        None
    }

    // Gas limits come from the script simulation, so it must not price below the source chain.
    fn script_fork_hardfork(
        chain_id: u64,
        timestamp: u64,
        endpoint_hardfork: Option<FoundryHardfork>,
        configured: Self,
    ) -> Option<FoundryHardfork> {
        endpoint_hardfork
            .filter(|&hardfork| Self::from_foundry_hardfork(hardfork).is_some())
            .or_else(|| Self::historical_hardfork(chain_id, timestamp))
            .filter(|&hardfork| {
                Self::from_foundry_hardfork(hardfork).is_some_and(|spec| spec > configured)
            })
    }
}

#[cfg(feature = "optimism")]
impl FromEvmVersion for OpSpecId {
    fn from_evm_version(version: EvmVersion) -> Self {
        match version {
            EvmVersion::Homestead
            | EvmVersion::TangerineWhistle
            | EvmVersion::SpuriousDragon
            | EvmVersion::Byzantium
            | EvmVersion::Constantinople
            | EvmVersion::Petersburg
            | EvmVersion::Istanbul
            | EvmVersion::Berlin
            | EvmVersion::London
            | EvmVersion::Paris => Self::BEDROCK,
            EvmVersion::Shanghai => Self::CANYON,
            EvmVersion::Cancun => Self::ECOTONE,
            EvmVersion::Prague => Self::ISTHMUS,
            EvmVersion::Osaka | EvmVersion::Amsterdam => Self::KARST,
        }
    }
}

#[cfg(feature = "optimism")]
impl ExecutionSpec for OpSpecId {
    // Returns the user-facing name for the active execution spec.
    fn evm_version_name(&self) -> String {
        let name: &'static str = (*self).into();
        name.to_string()
    }

    // Parses an unnamespaced Optimism hardfork name.
    fn from_network_hardfork(hardfork: &str) -> Option<Self> {
        OpHardfork::from_str(hardfork).ok().map(spec_id_from_optimism_hardfork)
    }

    // Converts only Optimism namespaced hardforks to an Optimism spec.
    fn from_foundry_hardfork(hardfork: FoundryHardfork) -> Option<Self> {
        match hardfork {
            FoundryHardfork::Optimism(hardfork) => Some(spec_id_from_optimism_hardfork(hardfork)),
            _ => None,
        }
    }

    fn fork_hardfork(
        chain_id: u64,
        timestamp: u64,
        endpoint_hardfork: Option<FoundryHardfork>,
    ) -> Option<FoundryHardfork> {
        let endpoint_hardfork =
            endpoint_hardfork.filter(|&hardfork| Self::from_foundry_hardfork(hardfork).is_some());
        if endpoint_hardfork.is_some() {
            return endpoint_hardfork;
        }

        // Base uses its own upgrade schedule. Without native Base support, retain the configured
        // EVM version instead of applying the incompatible OP schedule.
        #[cfg(not(feature = "base"))]
        if matches!(
            Chain::from_id(chain_id).named(),
            Some(NamedChain::Base | NamedChain::BaseSepolia)
        ) {
            return None;
        }

        Self::historical_hardfork(chain_id, timestamp)
    }

    fn historical_hardfork(chain_id: u64, timestamp: u64) -> Option<FoundryHardfork> {
        op_hardfork_at(Chain::from_id(chain_id), timestamp).map(FoundryHardfork::Optimism)
    }
}

impl FromEvmVersion for TempoHardfork {
    fn from_evm_version(_: EvmVersion) -> Self {
        latest_active_tempo_hardfork()
    }
}

impl ExecutionSpec for TempoHardfork {
    // Returns the user-facing name for the active execution spec.
    fn evm_version_name(&self) -> String {
        self.to_string()
    }

    // Parses an unnamespaced Tempo hardfork name.
    fn from_network_hardfork(hardfork: &str) -> Option<Self> {
        Self::from_str(hardfork).ok()
    }

    // Converts only Tempo namespaced hardforks to a Tempo spec.
    fn from_foundry_hardfork(hardfork: FoundryHardfork) -> Option<Self> {
        match hardfork {
            FoundryHardfork::Tempo(hardfork) => Some(hardfork),
            _ => None,
        }
    }

    fn reported_hardfork(self) -> Option<FoundryHardfork> {
        Some(self.into())
    }
}

#[cfg(feature = "monad")]
impl FromEvmVersion for MonadHardfork {
    fn from_evm_version(_: EvmVersion) -> Self {
        Self::default()
    }
}

#[cfg(feature = "monad")]
impl ExecutionSpec for MonadHardfork {
    // Returns the user-facing name for the active execution spec.
    fn evm_version_name(&self) -> String {
        self.to_string()
    }

    // Parses an unnamespaced Monad hardfork name.
    fn from_network_hardfork(hardfork: &str) -> Option<Self> {
        Self::from_str(hardfork).ok()
    }

    // Converts only Monad namespaced hardforks to a Monad spec.
    fn from_foundry_hardfork(hardfork: FoundryHardfork) -> Option<Self> {
        match hardfork {
            #[cfg(feature = "monad")]
            FoundryHardfork::Monad(hardfork) => Some(hardfork),
            _ => None,
        }
    }

    fn reported_hardfork(self) -> Option<FoundryHardfork> {
        Some(self.into())
    }
}

#[cfg(feature = "arc")]
impl FromEvmVersion for ArcSpecId {
    fn from_evm_version(_: EvmVersion) -> Self {
        Self::default()
    }
}

#[cfg(feature = "arc")]
impl ExecutionSpec for ArcSpecId {
    // Returns the user-facing name for the active execution spec.
    fn evm_version_name(&self) -> String {
        FoundryHardfork::from(*self).name()
    }

    // Parses an unnamespaced Arc hardfork name.
    fn from_network_hardfork(hardfork: &str) -> Option<Self> {
        Self::from_str(hardfork).ok()
    }

    // Converts only Arc namespaced hardforks to an Arc spec.
    fn from_foundry_hardfork(hardfork: FoundryHardfork) -> Option<Self> {
        match hardfork {
            FoundryHardfork::Arc(spec) => Some(spec),
            _ => None,
        }
    }

    fn reported_hardfork(self) -> Option<FoundryHardfork> {
        Some(self.into())
    }
}

#[cfg(feature = "base")]
impl FromEvmVersion for BaseSpecId {
    fn from_evm_version(version: EvmVersion) -> Self {
        let upgrade = match version {
            EvmVersion::Homestead
            | EvmVersion::TangerineWhistle
            | EvmVersion::SpuriousDragon
            | EvmVersion::Byzantium
            | EvmVersion::Constantinople
            | EvmVersion::Petersburg
            | EvmVersion::Istanbul
            | EvmVersion::Berlin
            | EvmVersion::London
            | EvmVersion::Paris => BaseUpgrade::Bedrock,
            EvmVersion::Shanghai => BaseUpgrade::Canyon,
            EvmVersion::Cancun => BaseUpgrade::Ecotone,
            EvmVersion::Prague => BaseUpgrade::Isthmus,
            EvmVersion::Osaka | EvmVersion::Amsterdam => BaseUpgrade::Azul,
        };
        Self::new(upgrade)
    }
}

#[cfg(feature = "base")]
impl ExecutionSpec for BaseSpecId {
    // Returns the user-facing name for the active execution spec.
    fn evm_version_name(&self) -> String {
        self.to_string()
    }

    // Parses an unnamespaced Base hardfork name.
    fn from_network_hardfork(hardfork: &str) -> Option<Self> {
        Self::from_str(hardfork).ok()
    }

    // Converts only Base namespaced hardforks to a Base spec.
    fn from_foundry_hardfork(hardfork: FoundryHardfork) -> Option<Self> {
        match hardfork {
            FoundryHardfork::Base(hardfork) => Some(Self::new(hardfork)),
            _ => None,
        }
    }

    fn reported_hardfork(self) -> Option<FoundryHardfork> {
        Some(FoundryHardfork::Base(self.upgrade()))
    }
}

/// Returns the spec id derived from [`EvmVersion`] for a given spec type.
pub fn evm_spec_id<SPEC: FromEvmVersion>(evm_version: EvmVersion) -> SPEC {
    SPEC::from_evm_version(evm_version)
}

/// Returns the latest Tempo hardfork that has an activation on a known Tempo network.
pub fn latest_active_tempo_hardfork() -> TempoHardfork {
    // Tempo currently publishes activation timestamps through chain-aware hardfork resolution.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(u64::MAX);
    TempoHardfork::from_chain_and_timestamp(4217, now)
        .or_else(|| TempoHardfork::from_chain_and_timestamp(42431, now))
        .unwrap_or_default()
}

// Parses an EVM version or network-specific hardfork into the given spec type.
pub fn evm_spec_id_from_str<SPEC: ExecutionSpec>(evm_version: &str) -> Option<SPEC> {
    let evm_version = evm_version.trim();

    if let Ok(version) = EvmVersion::from_str(evm_version) {
        return Some(evm_spec_id(version));
    }

    if let Some(spec) = SPEC::from_network_hardfork(evm_version) {
        return Some(spec);
    }

    FoundryHardfork::from_str(evm_version).ok().and_then(SPEC::from_foundry_hardfork)
}

/// Convert a `BlockNumberOrTag` into an `EthereumHardfork`.
pub fn ethereum_hardfork_from_block_tag(block: impl Into<BlockNumberOrTag>) -> EthereumHardfork {
    let num = match block.into() {
        BlockNumberOrTag::Earliest => 0,
        BlockNumberOrTag::Number(num) => num,
        _ => u64::MAX,
    };

    EthereumHardfork::from_mainnet_block_number(num)
}

/// Timestamp of Arbitrum One block 419260688, the first block of ArbOS 51 Dia, which brought the
/// Osaka EVM changes.
const ARBITRUM_ONE_OSAKA_TIMESTAMP: u64 = 1_767_891_600;

/// Timestamp of Arbitrum Sepolia block 217208472, the first block of ArbOS 50 Dia, which brought
/// the Osaka EVM changes. The block before it, still on ArbOS 40, has the same timestamp, so it
/// resolves to Osaka too.
const ARBITRUM_SEPOLIA_OSAKA_TIMESTAMP: u64 = 1_763_658_890;

/// Returns the Ethereum hardfork active on `chain` at `timestamp`, or `None` for unknown chains.
///
/// Extends the Arbitrum schedules of `alloy-hardforks`, which end at Prague, with Osaka.
pub fn ethereum_hardfork_at(chain: Chain, timestamp: u64) -> Option<EthereumHardfork> {
    let fork = EthereumHardfork::from_chain_and_timestamp(chain, timestamp)?;
    let osaka_timestamp = match chain.named() {
        Some(NamedChain::Arbitrum) => ARBITRUM_ONE_OSAKA_TIMESTAMP,
        Some(NamedChain::ArbitrumSepolia) => ARBITRUM_SEPOLIA_OSAKA_TIMESTAMP,
        _ => return Some(fork),
    };
    Some(if timestamp >= osaka_timestamp { fork.max(EthereumHardfork::Osaka) } else { fork })
}

/// Returns the OP Stack hardfork active on `chain` at `timestamp`, or `None` for unknown chains.
///
/// Extends the schedules of `alloy-op-hardforks` with Superchain members, which activate hardforks
/// together with OP Mainnet, or with OP Sepolia for their testnets, since Isthmus. Before Isthmus,
/// members that activated hardforks on their own schedule use it.
#[cfg(feature = "optimism")]
pub fn op_hardfork_at(chain: Chain, timestamp: u64) -> Option<OpHardfork> {
    OpHardfork::from_chain_and_timestamp(chain, timestamp).or_else(|| {
        let named = chain.named()?;
        let superchain = match named {
            NamedChain::Unichain
            | NamedChain::Ink
            | NamedChain::Soneium
            | NamedChain::Mode
            | NamedChain::Zora => Chain::optimism_mainnet(),
            NamedChain::UnichainSepolia
            | NamedChain::InkSepolia
            | NamedChain::SoneiumMinatoTestnet
            | NamedChain::ModeSepolia
            | NamedChain::ZoraSepolia => Chain::optimism_sepolia(),
            _ => return None,
        };
        let fork = OpHardfork::from_chain_and_timestamp(superchain, timestamp)?;
        if fork >= OpHardfork::Isthmus {
            return Some(fork);
        }
        let own = superchain_pre_isthmus_schedule(named);
        Some(own.iter().rev().find(|(_, at)| *at <= timestamp).map_or(fork, |(own, _)| *own))
    })
}

/// Pre-Isthmus activation timestamps of Superchain members whose schedule differed from OP
/// Mainnet's or OP Sepolia's, from the superchain registry; empty for members that matched it.
#[cfg(feature = "optimism")]
const fn superchain_pre_isthmus_schedule(chain: NamedChain) -> &'static [(OpHardfork, u64)] {
    match chain {
        NamedChain::Ink => &[(OpHardfork::Granite, 0), (OpHardfork::Holocene, 1_742_396_400)],
        NamedChain::Soneium => &[(OpHardfork::Granite, 0), (OpHardfork::Holocene, 1_738_573_200)],
        NamedChain::UnichainSepolia => {
            &[(OpHardfork::Granite, 0), (OpHardfork::Holocene, 1_734_559_200)]
        }
        NamedChain::SoneiumMinatoTestnet => &[
            (OpHardfork::Ecotone, 0),
            (OpHardfork::Granite, 1_730_106_000),
            (OpHardfork::Holocene, 1_734_685_200),
        ],
        NamedChain::ModeSepolia => &[
            (OpHardfork::Regolith, 0),
            (OpHardfork::Canyon, 1_703_203_200),
            (OpHardfork::Ecotone, 1_708_534_800),
            (OpHardfork::Fjord, 1_716_998_400),
            (OpHardfork::Granite, 1_723_478_400),
            (OpHardfork::Holocene, 1_732_633_200),
        ],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_hardforks::ethereum::mainnet::*;
    use tempo_hardfork::constants::{mainnet::*, moderato::*};

    #[test]
    fn test_ethereum_spec_id_mapping() {
        for (hardfork, expected) in [
            (EthereumHardfork::Frontier, SpecId::FRONTIER),
            (EthereumHardfork::Homestead, SpecId::HOMESTEAD),
            (EthereumHardfork::Dao, SpecId::HOMESTEAD),
            (EthereumHardfork::Tangerine, SpecId::TANGERINE),
            (EthereumHardfork::SpuriousDragon, SpecId::SPURIOUS_DRAGON),
            (EthereumHardfork::Byzantium, SpecId::BYZANTIUM),
            (EthereumHardfork::Constantinople, SpecId::PETERSBURG),
            (EthereumHardfork::Petersburg, SpecId::PETERSBURG),
            (EthereumHardfork::Istanbul, SpecId::ISTANBUL),
            (EthereumHardfork::MuirGlacier, SpecId::ISTANBUL),
            (EthereumHardfork::Berlin, SpecId::BERLIN),
            (EthereumHardfork::London, SpecId::LONDON),
            (EthereumHardfork::ArrowGlacier, SpecId::LONDON),
            (EthereumHardfork::GrayGlacier, SpecId::LONDON),
            (EthereumHardfork::Paris, SpecId::MERGE),
            (EthereumHardfork::Shanghai, SpecId::SHANGHAI),
            (EthereumHardfork::Cancun, SpecId::CANCUN),
            (EthereumHardfork::Prague, SpecId::PRAGUE),
            (EthereumHardfork::Osaka, SpecId::OSAKA),
            (EthereumHardfork::Bpo1, SpecId::OSAKA),
            (EthereumHardfork::Bpo2, SpecId::OSAKA),
            (EthereumHardfork::Bpo3, SpecId::OSAKA),
            (EthereumHardfork::Bpo4, SpecId::OSAKA),
            (EthereumHardfork::Bpo5, SpecId::OSAKA),
            (EthereumHardfork::Amsterdam, SpecId::AMSTERDAM),
        ] {
            assert_eq!(spec_id_from_ethereum_hardfork(hardfork), expected, "{hardfork}");
        }
    }

    #[test]
    fn test_tempo_spec_id_mapping() {
        assert_eq!(spec_id_from_tempo_hardfork(TempoHardfork::Genesis), SpecId::OSAKA);
        assert_eq!(spec_id_from_tempo_hardfork(TempoHardfork::T8), SpecId::OSAKA);
    }

    #[test]
    fn test_tempo_evm_version_defaults_to_latest_active_hardfork() {
        let latest = latest_active_tempo_hardfork();
        assert_eq!(evm_spec_id::<TempoHardfork>(EvmVersion::Osaka), latest);
    }

    #[test]
    #[cfg(feature = "monad")]
    fn test_monad_hardfork_parsing() {
        assert_eq!(
            "monad:MonadNine".parse::<FoundryHardfork>().unwrap(),
            FoundryHardfork::Monad(MonadHardfork::MonadNine)
        );
        assert_eq!(
            "monad:MonadTen".parse::<FoundryHardfork>().unwrap(),
            FoundryHardfork::Monad(MonadHardfork::MonadTen)
        );
        assert_eq!(
            "m:MonadNext".parse::<FoundryHardfork>().unwrap(),
            FoundryHardfork::Monad(MonadHardfork::MonadNext)
        );
    }

    #[test]
    fn test_hardfork_namespace_parsing() {
        let cases = [
            ("prague", Ok(FoundryHardfork::Ethereum(EthereumHardfork::Prague))),
            ("eth:prague", Ok(FoundryHardfork::Ethereum(EthereumHardfork::Prague))),
            ("ethereum:Osaka", Ok(FoundryHardfork::Ethereum(EthereumHardfork::Osaka))),
            (" ETH : Prague ", Ok(FoundryHardfork::Ethereum(EthereumHardfork::Prague))),
            ("t:T5", Ok(FoundryHardfork::Tempo(TempoHardfork::T5))),
            ("tempo:t5", Ok(FoundryHardfork::Tempo(TempoHardfork::T5))),
            #[cfg(feature = "optimism")]
            ("op:Isthmus", Ok(FoundryHardfork::Optimism(OpHardfork::Isthmus))),
            #[cfg(feature = "optimism")]
            ("optimism:jovian", Ok(FoundryHardfork::Optimism(OpHardfork::Jovian))),
            #[cfg(not(feature = "optimism"))]
            ("op:prague", Err("hardfork namespace 'op' requires the `optimism` feature")),
            #[cfg(feature = "base")]
            ("base:azul", Ok(FoundryHardfork::Base(BaseUpgrade::Azul))),
            #[cfg(not(feature = "base"))]
            ("base:prague", Err("hardfork namespace 'base' requires the `base` feature")),
            #[cfg(feature = "monad")]
            ("m:MonadTen", Ok(FoundryHardfork::Monad(MonadHardfork::MonadTen))),
            #[cfg(feature = "monad")]
            ("monad:monadnine", Ok(FoundryHardfork::Monad(MonadHardfork::MonadNine))),
            #[cfg(not(feature = "monad"))]
            ("monad:prague", Err("hardfork namespace 'monad' requires the `monad` feature")),
            #[cfg(feature = "arc")]
            ("arc:Zero8", Ok(FoundryHardfork::arc(ArcHardfork::Zero8))),
            #[cfg(feature = "arc")]
            ("ARC:zero6", Ok(FoundryHardfork::arc(ArcHardfork::Zero6))),
            #[cfg(not(feature = "arc"))]
            ("arc:zero8", Err("hardfork namespace 'arc' requires the `arc` feature")),
            ("foo:prague", Err("unknown hardfork namespace 'foo'")),
            ("Foo:Prague", Err("unknown hardfork namespace 'foo'")),
        ];

        for (input, expected) in cases {
            assert_eq!(
                input.parse::<FoundryHardfork>(),
                expected.map_err(str::to_string),
                "{input}"
            );
        }
    }

    #[test]
    #[cfg(feature = "monad")]
    fn test_monad_hardfork_serialization() {
        assert_eq!(
            String::from(FoundryHardfork::Monad(MonadHardfork::MonadEight)),
            "monad:MonadEight"
        );
        assert_eq!(FoundryHardfork::Monad(MonadHardfork::MonadEight).namespace(), Some("monad"));
        assert_eq!(FoundryHardfork::Monad(MonadHardfork::MonadEight).name(), "MonadEight");
    }

    #[test]
    #[cfg(feature = "monad")]
    fn test_monad_hardfork_spec_id_mapping() {
        assert_eq!(SpecId::from(FoundryHardfork::Monad(MonadHardfork::MonadEight)), SpecId::PRAGUE);
        assert_eq!(SpecId::from(FoundryHardfork::Monad(MonadHardfork::MonadNine)), SpecId::OSAKA);
        assert_eq!(SpecId::from(FoundryHardfork::Monad(MonadHardfork::MonadTen)), SpecId::OSAKA);
        assert_eq!(
            MonadHardfork::from(FoundryHardfork::Monad(MonadHardfork::MonadNext)),
            MonadHardfork::MonadNext
        );
    }

    #[test]
    #[cfg(feature = "arc")]
    fn test_arc_hardfork_serialization_and_spec() {
        let zero7 = FoundryHardfork::arc(ArcHardfork::Zero7);
        assert_eq!(String::from(zero7), "arc:Zero7");
        assert_eq!(zero7.namespace(), Some("arc"));
        assert_eq!(zero7.name(), "Zero7");
        assert_eq!(SpecId::from(FoundryHardfork::arc(ArcHardfork::Zero4)), SpecId::PRAGUE);
        assert_eq!(SpecId::from(zero7), SpecId::OSAKA);
        assert_eq!(ArcSpecId::from_foundry_hardfork(zero7), Some(ArcHardfork::Zero7.into()));
        assert_eq!(ArcSpecId::from_foundry_hardfork(EthereumHardfork::Prague.into()), None);
        assert_eq!(ArcSpecId::from_network_hardfork("zero7"), Some(ArcHardfork::Zero7.into()));
        assert_eq!(ArcSpecId::from(ArcHardfork::Zero7).reported_hardfork(), Some(zero7));
        assert_eq!(evm_spec_id::<ArcSpecId>(EvmVersion::Prague), ArcHardfork::Zero8.into());
    }

    #[test]
    #[cfg(feature = "arc")]
    fn test_arc_hardfork_from_chain_and_timestamp() {
        let at = FoundryHardfork::from_chain_and_timestamp;
        assert_eq!(at(5_042, 0), Some(FoundryHardfork::arc(ArcHardfork::Zero6)));
        assert_eq!(at(5_042, 1_789_052_400), Some(FoundryHardfork::arc(ArcHardfork::Zero8)));
        assert_eq!(at(5_042_002, 1_781_791_200), Some(FoundryHardfork::arc(ArcHardfork::Zero7)));
        assert_eq!(SpecId::from(at(5_042_002, 1_779_890_399).unwrap()), SpecId::PRAGUE);
        for timestamp in [1_779_890_400, 1_779_894_516] {
            let fork = at(5_042_002, timestamp).unwrap();
            assert_eq!(ArcHardfork::from(fork), ArcHardfork::Zero4);
            assert_eq!(SpecId::from(fork), SpecId::OSAKA);
            assert_eq!(String::from(fork).parse(), Ok(fork));
            assert_eq!(ArcSpecId::from(fork).reported_hardfork(), Some(fork));
        }
        // Testnet blocks before Zero3 run Zero3's rules.
        assert_eq!(at(5_042_002, 0), Some(FoundryHardfork::arc(ArcHardfork::Zero3)));
        assert_eq!(ArcSpecId::historical_hardfork(1, 0), None);
    }

    #[test]
    fn test_tempo_hardfork_from_chain_and_timestamp() {
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(4217, u64::MAX),
            Some(FoundryHardfork::Tempo(TempoHardfork::T15))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(42431, u64::MAX),
            Some(FoundryHardfork::Tempo(TempoHardfork::T15))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T15_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T14))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T15_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T15))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                MODERATO_CHAIN_ID,
                MODERATO_T15_TIMESTAMP - 1
            ),
            Some(FoundryHardfork::Tempo(TempoHardfork::T14))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T15_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T15))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T14_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T13))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T14_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T14))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                MODERATO_CHAIN_ID,
                MODERATO_T14_TIMESTAMP - 1
            ),
            Some(FoundryHardfork::Tempo(TempoHardfork::T13))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T14_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T14))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T13_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T12))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T13_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T13))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                MODERATO_CHAIN_ID,
                MODERATO_T13_TIMESTAMP - 1
            ),
            Some(FoundryHardfork::Tempo(TempoHardfork::T12))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T13_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T13))
        );

        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T6_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T5))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T6_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T6))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T7_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T6))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T7_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T7))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T8_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T7))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T8_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T8))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T9_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T8))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MAINNET_CHAIN_ID, MAINNET_T9_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T9))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T6_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T5))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T6_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T6))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T7_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T6))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T7_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T7))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T8_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T7))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T8_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T8))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T9_TIMESTAMP - 1),
            Some(FoundryHardfork::Tempo(TempoHardfork::T8))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(MODERATO_CHAIN_ID, MODERATO_T9_TIMESTAMP),
            Some(FoundryHardfork::Tempo(TempoHardfork::T9))
        );
    }

    #[test]
    #[cfg(feature = "monad")]
    fn test_monad_hardfork_from_chain_and_timestamp() {
        let mainnet_ten = MonadHardfork::MonadTen.mainnet_activation_timestamp().unwrap();
        let testnet_ten = MonadHardfork::MonadTen.testnet_activation_timestamp().unwrap();

        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                monad_evm2::MONAD_MAINNET_CHAIN_ID,
                1_763_648_999,
            ),
            Some(FoundryHardfork::Monad(MonadHardfork::MonadEight))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                monad_evm2::MONAD_MAINNET_CHAIN_ID,
                1_773_930_600,
            ),
            Some(FoundryHardfork::Monad(MonadHardfork::MonadNine))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                monad_evm2::MONAD_MAINNET_CHAIN_ID,
                mainnet_ten - 1,
            ),
            Some(FoundryHardfork::Monad(MonadHardfork::MonadNine))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                monad_evm2::MONAD_MAINNET_CHAIN_ID,
                mainnet_ten,
            ),
            Some(FoundryHardfork::Monad(MonadHardfork::MonadTen))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                monad_evm2::MONAD_TESTNET_CHAIN_ID,
                1_773_152_999,
            ),
            Some(FoundryHardfork::Monad(MonadHardfork::MonadEight))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                monad_evm2::MONAD_TESTNET_CHAIN_ID,
                1_773_153_000,
            ),
            Some(FoundryHardfork::Monad(MonadHardfork::MonadNine))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                monad_evm2::MONAD_TESTNET_CHAIN_ID,
                testnet_ten - 1,
            ),
            Some(FoundryHardfork::Monad(MonadHardfork::MonadNine))
        );
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(
                monad_evm2::MONAD_TESTNET_CHAIN_ID,
                testnet_ten,
            ),
            Some(FoundryHardfork::Monad(MonadHardfork::MonadTen))
        );
    }

    #[test]
    fn test_evm_spec_id_from_str_parses_network_hardforks() {
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("T3"), Some(TempoHardfork::T3));
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("tempo:T2"), Some(TempoHardfork::T2));
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("tempo:T7"), Some(TempoHardfork::T7));
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("tempo:T8"), Some(TempoHardfork::T8));
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("tempo:T13"), Some(TempoHardfork::T13));
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("T13"), Some(TempoHardfork::T13));
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("tempo:T14"), Some(TempoHardfork::T14));
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("T14"), Some(TempoHardfork::T14));
        assert_eq!(evm_spec_id_from_str::<TempoHardfork>("ethereum:prague"), None);

        #[cfg(feature = "monad")]
        {
            assert_eq!(
                evm_spec_id_from_str::<MonadHardfork>("MonadNine"),
                Some(MonadHardfork::MonadNine)
            );
            assert_eq!(
                evm_spec_id_from_str::<MonadHardfork>("MonadTen"),
                Some(MonadHardfork::MonadTen)
            );
            assert_eq!(
                evm_spec_id_from_str::<MonadHardfork>("monad:MonadEight"),
                Some(MonadHardfork::MonadEight)
            );
            assert_eq!(evm_spec_id_from_str::<MonadHardfork>("tempo:T3"), None);
        }
    }

    #[test]
    fn test_evm_version_names() {
        for (input, spec, name) in [
            ("spuriousDragon", SpecId::SPURIOUS_DRAGON, "Spurious"),
            ("paris", SpecId::MERGE, "Merge"),
            ("cancun", SpecId::CANCUN, "Cancun"),
            ("ethereum:prague", SpecId::PRAGUE, "Prague"),
            ("Amsterdam", SpecId::AMSTERDAM, "Amsterdam"),
        ] {
            assert_eq!(evm_spec_id_from_str::<SpecId>(input), Some(spec), "{input}");
            assert_eq!(spec.evm_version_name(), name, "{input}");
        }
        assert_eq!(TempoHardfork::T3.evm_version_name(), "T3");
        assert_eq!(
            TempoHardfork::T3.reported_hardfork(),
            Some(FoundryHardfork::Tempo(TempoHardfork::T3))
        );
    }

    #[test]
    fn test_hardfork_from_block_tag_numbers() {
        assert_eq!(
            ethereum_hardfork_from_block_tag(MAINNET_HOMESTEAD_BLOCK - 1),
            EthereumHardfork::Frontier
        );
        assert_eq!(
            ethereum_hardfork_from_block_tag(MAINNET_LONDON_BLOCK + 1),
            EthereumHardfork::London
        );
    }

    #[test]
    fn test_from_chain_and_timestamp_ethereum_mainnet() {
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(1, 0),
            Some(FoundryHardfork::Ethereum(EthereumHardfork::Frontier))
        );
        // Shanghai activated at timestamp 1681338455 on mainnet
        assert_eq!(
            FoundryHardfork::from_chain_and_timestamp(1, 1_681_338_455),
            Some(FoundryHardfork::Ethereum(EthereumHardfork::Shanghai))
        );
    }

    #[test]
    fn test_from_chain_and_timestamp_sepolia() {
        let sepolia_chain_id = 11155111;
        assert!(FoundryHardfork::from_chain_and_timestamp(sepolia_chain_id, u64::MAX).is_some());
    }

    #[test]
    fn test_from_chain_and_timestamp_unknown_chain() {
        assert_eq!(FoundryHardfork::from_chain_and_timestamp(999999, 0), None);
    }

    #[cfg(feature = "base")]
    mod base {
        use super::*;
        use base_common_genesis::UpgradeConfig;

        #[test]
        fn test_base_hardfork_serialization() {
            assert_eq!(String::from(FoundryHardfork::Base(BaseUpgrade::Azul)), "base:Azul");
            assert_eq!(FoundryHardfork::Base(BaseUpgrade::Azul).namespace(), Some("base"));
            assert_eq!(FoundryHardfork::Base(BaseUpgrade::Azul).name(), "Azul");
        }

        #[test]
        fn test_base_hardfork_spec_id_mapping() {
            assert_eq!(SpecId::from(FoundryHardfork::Base(BaseUpgrade::Azul)), SpecId::OSAKA);
            assert_eq!(SpecId::from(FoundryHardfork::Base(BaseUpgrade::Jovian)), SpecId::PRAGUE);
            assert_eq!(
                BaseSpecId::from(FoundryHardfork::Base(BaseUpgrade::Azul)),
                BaseSpecId::new(BaseUpgrade::Azul)
            );
        }

        #[test]
        fn test_base_hardfork_parsing() {
            assert_eq!(
                "base:Azul".parse::<FoundryHardfork>().unwrap(),
                FoundryHardfork::Base(BaseUpgrade::Azul)
            );
            assert_eq!(
                "base:Beryl".parse::<FoundryHardfork>().unwrap(),
                FoundryHardfork::Base(BaseUpgrade::Beryl)
            );
        }

        #[test]
        fn test_base_hardfork_from_chain_and_timestamp() {
            let mainnet_config = UpgradeConfig::BASE_MAINNET;
            let sepolia_config = UpgradeConfig::BASE_SEPOLIA;
            assert_eq!(
                FoundryHardfork::from_chain_and_timestamp(8453, u64::MAX),
                Some(FoundryHardfork::Base(BaseUpgrade::Denim))
            );
            assert_eq!(
                FoundryHardfork::from_chain_and_timestamp(84532, u64::MAX),
                Some(FoundryHardfork::Base(BaseUpgrade::Denim))
            );
            assert_eq!(
                FoundryHardfork::from_chain_and_timestamp(8453, mainnet_config.base.azul.unwrap()),
                Some(FoundryHardfork::Base(BaseUpgrade::Azul))
            );
            assert_eq!(
                FoundryHardfork::from_chain_and_timestamp(84532, sepolia_config.base.azul.unwrap()),
                Some(FoundryHardfork::Base(BaseUpgrade::Azul))
            );
            assert_eq!(
                FoundryHardfork::from_chain_and_timestamp(
                    8453,
                    mainnet_config.base.azul.unwrap() - 1
                ),
                Some(FoundryHardfork::Base(BaseUpgrade::Jovian))
            );
            assert_eq!(
                FoundryHardfork::from_chain_and_timestamp(
                    84532,
                    sepolia_config.base.azul.unwrap() - 1
                ),
                Some(FoundryHardfork::Base(BaseUpgrade::Jovian))
            );
        }

        #[test]
        fn test_evm_spec_id_from_str_parses_base_upgrades() {
            assert_eq!(
                evm_spec_id_from_str::<BaseSpecId>("Azul"),
                Some(BaseSpecId::new(BaseUpgrade::Azul))
            );
            assert_eq!(
                evm_spec_id_from_str::<BaseSpecId>("base:Beryl"),
                Some(BaseSpecId::new(BaseUpgrade::Beryl))
            );
            assert_eq!(evm_spec_id_from_str::<BaseSpecId>("tempo:T3"), None);
        }
    }

    #[cfg(feature = "optimism")]
    mod optimism {
        use super::*;

        #[cfg(feature = "base")]
        use base_common_genesis::UpgradeConfig;

        #[test]
        fn test_optimism_spec_id_mapping() {
            assert_eq!(spec_id_from_optimism_hardfork(OpHardfork::Bedrock), OpSpecId::BEDROCK);
            assert_eq!(spec_id_from_optimism_hardfork(OpHardfork::Regolith), OpSpecId::REGOLITH);

            // Test latest hardforks
            assert_eq!(spec_id_from_optimism_hardfork(OpHardfork::Holocene), OpSpecId::HOLOCENE);
            assert_eq!(spec_id_from_optimism_hardfork(OpHardfork::Karst), OpSpecId::KARST);
            assert_eq!(spec_id_from_optimism_hardfork(OpHardfork::Lagoon), OpSpecId::LAGOON);
            assert_eq!(eth_spec_id_from_optimism_hardfork(OpHardfork::Jovian), SpecId::PRAGUE);
            assert_eq!(eth_spec_id_from_optimism_hardfork(OpHardfork::Karst), SpecId::OSAKA);
            assert_eq!(eth_spec_id_from_optimism_hardfork(OpHardfork::Lagoon), SpecId::OSAKA);
            assert_eq!(evm_spec_id::<OpSpecId>(EvmVersion::Osaka), OpSpecId::KARST);
        }

        #[test]
        fn test_optimism_evm_version_names() {
            for (input, spec, name) in [
                ("prague", OpSpecId::ISTHMUS, "Isthmus"),
                ("isthmus", OpSpecId::ISTHMUS, "Isthmus"),
                ("optimism:jovian", OpSpecId::JOVIAN, "Jovian"),
            ] {
                assert_eq!(evm_spec_id_from_str::<OpSpecId>(input), Some(spec), "{input}");
                assert_eq!(spec.evm_version_name(), name, "{input}");
            }
        }

        #[test]
        fn test_from_chain_and_timestamp_op_mainnet() {
            let op_chain_id = 10;
            assert!(matches!(
                FoundryHardfork::from_chain_and_timestamp(op_chain_id, u64::MAX),
                Some(FoundryHardfork::Optimism(_))
            ));
        }

        #[test]
        #[cfg(feature = "base")]
        fn test_base_chain_historical_hardfork_is_execution_family_specific() {
            let chains = [
                (8453, UpgradeConfig::BASE_MAINNET.ecotone_time.unwrap()),
                (84532, UpgradeConfig::BASE_SEPOLIA.ecotone_time.unwrap()),
            ];

            for (chain_id, timestamp) in chains {
                assert_eq!(
                    FoundryHardfork::from_chain_and_timestamp(chain_id, timestamp),
                    Some(FoundryHardfork::Base(BaseUpgrade::Ecotone))
                );
                assert_eq!(
                    BaseSpecId::historical_hardfork(chain_id, timestamp),
                    Some(FoundryHardfork::Base(BaseUpgrade::Ecotone))
                );
                assert_eq!(
                    OpSpecId::historical_hardfork(chain_id, timestamp),
                    Some(FoundryHardfork::Optimism(OpHardfork::Ecotone))
                );
                assert_eq!(
                    OpSpecId::fork_hardfork(chain_id, timestamp, None),
                    Some(FoundryHardfork::Optimism(OpHardfork::Ecotone))
                );
            }
        }

        /// Base is an OP-stack chain, so without the `base` feature its chain IDs must still map
        /// to an Optimism hardfork rather than resolving to nothing.
        #[test]
        #[cfg(not(feature = "base"))]
        fn test_from_chain_and_timestamp_base() {
            let base_chain_id = 8453;
            assert!(matches!(
                FoundryHardfork::from_chain_and_timestamp(base_chain_id, u64::MAX),
                Some(FoundryHardfork::Optimism(_))
            ));
        }

        #[test]
        fn superchain_members_follow_superchain_schedule() {
            let unichain = Chain::from_named(NamedChain::Unichain);
            let unichain_sepolia = Chain::from_named(NamedChain::UnichainSepolia);
            for (chain, isthmus, karst) in [
                (
                    unichain,
                    alloy_op_hardforks::OP_MAINNET_ISTHMUS_TIMESTAMP,
                    alloy_op_hardforks::OP_MAINNET_KARST_TIMESTAMP,
                ),
                (
                    unichain_sepolia,
                    alloy_op_hardforks::OP_SEPOLIA_ISTHMUS_TIMESTAMP,
                    alloy_op_hardforks::OP_SEPOLIA_KARST_TIMESTAMP,
                ),
            ] {
                assert_eq!(
                    op_hardfork_at(chain, isthmus - 1),
                    Some(OpHardfork::Holocene),
                    "{chain}"
                );
                assert_eq!(op_hardfork_at(chain, isthmus), Some(OpHardfork::Isthmus), "{chain}");
                assert_eq!(op_hardfork_at(chain, karst - 1), Some(OpHardfork::Jovian), "{chain}");
                assert_eq!(op_hardfork_at(chain, karst), Some(OpHardfork::Karst), "{chain}");
                assert_eq!(
                    FoundryHardfork::from_chain_and_timestamp(chain.id(), karst),
                    Some(FoundryHardfork::Optimism(OpHardfork::Karst)),
                    "{chain}"
                );
            }

            // Before Isthmus, members follow their own schedule where it differed.
            let minato = Chain::from_named(NamedChain::SoneiumMinatoTestnet);
            assert_eq!(op_hardfork_at(minato, 1_725_000_000), Some(OpHardfork::Ecotone));
            assert_eq!(op_hardfork_at(minato, 1_730_106_000), Some(OpHardfork::Granite));
            let ink = Chain::from_named(NamedChain::Ink);
            assert_eq!(op_hardfork_at(ink, 1_740_000_000), Some(OpHardfork::Granite));
            assert_eq!(op_hardfork_at(ink, 1_742_396_400), Some(OpHardfork::Holocene));
            assert_eq!(op_hardfork_at(unichain, 1_740_000_000), Some(OpHardfork::Holocene));
            let mode_sepolia = Chain::from_named(NamedChain::ModeSepolia);
            assert_eq!(op_hardfork_at(mode_sepolia, 1_703_203_199), Some(OpHardfork::Regolith));

            // Other chains, including OP Stack chains on their own schedule, keep resolving to
            // nothing.
            assert_eq!(op_hardfork_at(Chain::from_named(NamedChain::OpBNBMainnet), u64::MAX), None);
            assert_eq!(op_hardfork_at(Chain::mainnet(), u64::MAX), None);
            assert_eq!(op_hardfork_at(Chain::from_id(31337), u64::MAX), None);
        }
    }

    #[test]
    fn arbitrum_resolves_osaka_from_dia() {
        for (chain_id, osaka) in
            [(42161, ARBITRUM_ONE_OSAKA_TIMESTAMP), (421614, ARBITRUM_SEPOLIA_OSAKA_TIMESTAMP)]
        {
            assert_eq!(
                FoundryHardfork::from_chain_and_timestamp(chain_id, osaka - 1),
                Some(FoundryHardfork::Ethereum(EthereumHardfork::Prague))
            );
            assert_eq!(
                FoundryHardfork::from_chain_and_timestamp(chain_id, osaka),
                Some(FoundryHardfork::Ethereum(EthereumHardfork::Osaka))
            );
        }
    }

    #[test]
    fn unprefixed_hardfork_suggests_namespace() {
        assert_eq!(
            FoundryHardfork::from_str("T13").unwrap_err(),
            "unknown ethereum hardfork 'T13'; did you mean 'tempo:T13'?"
        );
        assert_eq!(
            FoundryHardfork::from_str("NotAFork").unwrap_err(),
            "unknown ethereum hardfork 'NotAFork'"
        );
        assert_eq!(
            FoundryHardfork::from_str("ethereum:T13").unwrap_err(),
            "unknown ethereum hardfork 'T13'; did you mean 'tempo:T13'?"
        );
        assert_eq!(
            FoundryHardfork::from_str("prague").unwrap(),
            FoundryHardfork::Ethereum(EthereumHardfork::Prague)
        );
    }
}
