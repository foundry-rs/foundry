use alloy_primitives::{Address, hex, keccak256_uncached};
use alloy_signer_local::PrivateKeySigner;
use clap::Parser;
use eyre::{Result, WrapErr};
use foundry_cli::json::print_json_success;
use foundry_common::{fs::write_sensitive_json_file, sh_println, shell};
use k256::{
    AffinePoint, ProjectivePoint, Scalar,
    elliptic_curve::{BatchNormalize, sec1::ToEncodedPoint},
};
use rayon::iter::{self, ParallelIterator};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    iter::successors,
    path::{Path, PathBuf},
    time::Instant,
};

/// Number of consecutive private keys tried from each random one.
const KEYS_PER_START: usize = 1024;

/// CLI arguments for `cast wallet vanity`.
#[derive(Clone, Debug, Parser)]
pub struct VanityArgs {
    /// Prefix regex pattern or hex string.
    #[arg(long, value_name = "PATTERN", required_unless_present = "ends_with")]
    pub starts_with: Option<String>,

    /// Suffix regex pattern or hex string.
    #[arg(long, value_name = "PATTERN")]
    pub ends_with: Option<String>,

    // 2^64-1 is max possible nonce per [eip-2681](https://eips.ethereum.org/EIPS/eip-2681).
    /// Generate a vanity contract address created by the generated keypair with the specified
    /// nonce.
    #[arg(long)]
    pub nonce: Option<u64>,

    /// Path to save the generated vanity contract address to.
    ///
    /// If provided, the generated vanity addresses will appended to a JSON array in the specified
    /// file.
    #[arg(
        long,
        value_hint = clap::ValueHint::FilePath,
        value_name = "PATH",
    )]
    pub save_path: Option<PathBuf>,
}

/// WalletData contains address and private_key information for a wallet.
#[derive(Serialize, Deserialize)]
struct WalletData {
    address: String,
    private_key: String,
}

/// Wallets is a collection of WalletData.
#[derive(Default, Serialize, Deserialize)]
struct Wallets {
    wallets: Vec<WalletData>,
}

impl WalletData {
    fn new(wallet: &PrivateKeySigner) -> Self {
        Self {
            address: wallet.address().to_checksum(None),
            private_key: hex::encode_prefixed(wallet.to_bytes()),
        }
    }
}

impl VanityArgs {
    pub fn run(self) -> Result<PrivateKeySigner> {
        let Self { starts_with, ends_with, nonce, save_path } = self;

        let matcher = Matcher {
            left: starts_with.as_deref().map(|p| parse_pattern(p, true)).transpose()?,
            right: ends_with.as_deref().map(|p| parse_pattern(p, false)).transpose()?,
        };
        // Generation never stops for patterns that no address satisfies, so reject them up front.
        if let (Some(start), Some(end)) = (&starts_with, &ends_with)
            && hex_patterns_conflict(start, end)
        {
            eyre::bail!("no address can start with {start} and end with {end}");
        }

        sh_status!("Starting to generate vanity address...")?;
        let timer = Instant::now();
        let wallet = find_vanity(&matcher, nonce);

        if let Some(save_path) = save_path {
            save_wallet_to_file(&wallet, &save_path)?;
        }

        let contract_address = nonce.map(|nonce| wallet.address().create(nonce).to_checksum(None));
        let WalletData { address, private_key } = WalletData::new(&wallet);

        if shell::is_json() {
            print_json_success(json!({
                "address": address,
                "private_key": private_key,
                "contract_address": contract_address,
            }))?;
        } else {
            sh_println!(
                "Successfully found vanity address in {:.3} seconds.{}{}\nAddress: {}\nPrivate Key: {}",
                timer.elapsed().as_secs_f64(),
                if contract_address.is_some() { "\nContract address: " } else { "" },
                contract_address.unwrap_or_default(),
                address,
                private_key,
            )?;
        }

        Ok(wallet)
    }
}

/// Saves the specified `wallet` to a 'vanity_addresses.json' file at the given `save_path`.
/// If the file exists, the wallet data is appended to the existing content;
/// otherwise, a new file is created.
fn save_wallet_to_file(wallet: &PrivateKeySigner, path: &Path) -> Result<()> {
    let mut wallets = if path.exists() {
        let data = fs::read_to_string(path)?;
        if data.trim().is_empty() {
            Wallets::default()
        } else {
            serde_json::from_str::<Wallets>(&data)
                .wrap_err_with(|| format!("failed to parse wallet file {}", path.display()))?
        }
    } else {
        Wallets::default()
    };

    wallets.wallets.push(WalletData::new(wallet));

    write_sensitive_json_file(path, &wallets)?;
    Ok(())
}

/// Generates random wallets in parallel until `matcher` matches the wallet address, or the
/// contract address it creates at `nonce` when one is given.
///
/// Adding the generator to a public key gives the one of the next private key, which is much
/// cheaper than deriving it. So each random key is only the start of [`KEYS_PER_START`] tries.
fn find_vanity(matcher: &Matcher, nonce: Option<u64>) -> PrivateKeySigner {
    iter::repeat(())
        .find_map_any(|()| {
            let start = PrivateKeySigner::random();
            let public_key = ProjectivePoint::from(*start.credential().verifying_key().as_affine());
            let public_keys =
                successors(Some(public_key), |key| Some(*key + AffinePoint::GENERATOR))
                    .take(KEYS_PER_START)
                    .collect::<Vec<_>>();
            let index = ProjectivePoint::batch_normalize(public_keys.as_slice()).iter().position(
                |public_key| {
                    let public_key = public_key.to_encoded_point(false);
                    // Keys do not repeat, so caching their hashes would only cost time.
                    let hash = keccak256_uncached(&public_key.as_bytes()[1..]);
                    let address = Address::from_word(hash);
                    matcher.is_match(&nonce.map_or(address, |nonce| address.create(nonce)))
                },
            )?;
            let private_key = **start.as_nonzero_scalar() + Scalar::from(index as u64);
            PrivateKeySigner::from_field_bytes(&private_key.to_bytes()).ok()
        })
        .expect("infinite iterator")
}

/// A vanity pattern: an exact byte prefix/suffix, or a regex over the lowercase hex address.
#[derive(Debug)]
enum Pattern {
    Exact(Vec<u8>),
    Re(Regex),
}

/// Optional start and end patterns an address must satisfy.
struct Matcher {
    left: Option<Pattern>,
    right: Option<Pattern>,
}

impl Matcher {
    fn is_match(&self, addr: &Address) -> bool {
        let bytes = addr.as_slice();
        let mut encoded = None;
        let mut matches = |pattern: &Pattern, exact: fn(&[u8], &[u8]) -> bool| match pattern {
            Pattern::Exact(hex) => exact(bytes, hex),
            Pattern::Re(re) => re.is_match(encoded.get_or_insert_with(|| hex::encode(bytes))),
        };
        self.left.as_ref().is_none_or(|p| matches(p, <[u8]>::starts_with))
            && self.right.as_ref().is_none_or(|p| matches(p, <[u8]>::ends_with))
    }
}

fn parse_pattern(pattern: &str, is_start: bool) -> Result<Pattern> {
    let pattern =
        pattern.strip_prefix("0x").or_else(|| pattern.strip_prefix("0X")).unwrap_or(pattern);
    if pattern.is_empty() {
        return Err(eyre::eyre!("Vanity pattern cannot be empty"));
    }

    let is_hex = pattern.bytes().all(|byte| byte.is_ascii_hexdigit());
    if is_hex && pattern.len() > 40 {
        return Err(eyre::eyre!("Hex pattern must be less than 20 bytes"));
    }

    if let Ok(decoded) = hex::decode(pattern) {
        return Ok(Pattern::Exact(decoded));
    }
    // a non regex literal containing non-hex characters can never match
    if !is_hex && pattern.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(eyre::eyre!("Pattern contains non-hex characters and can never match"));
    }
    let (prefix, suffix) = if is_start { ("^", "") } else { ("", "$") };
    let pattern = if is_hex { pattern.to_ascii_lowercase() } else { pattern.to_string() };
    Ok(Pattern::Re(Regex::new(&format!("{prefix}{pattern}{suffix}"))?))
}

/// Returns whether hex `start` and `end` patterns, each at most 40 digits, overlap on different
/// digits, so that no address matches both.
fn hex_patterns_conflict(start: &str, end: &str) -> bool {
    let [start, end] =
        [start, end].map(|p| p.strip_prefix("0x").or_else(|| p.strip_prefix("0X")).unwrap_or(p));
    let is_hex = |p: &str| p.bytes().all(|byte| byte.is_ascii_hexdigit());
    let overlap = (start.len() + end.len()).saturating_sub(2 * Address::len_bytes());
    is_hex(start)
        && is_hex(end)
        && overlap > 0
        && !start[start.len() - overlap..].eq_ignore_ascii_case(&end[..overlap])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn single(pattern: &str, is_start: bool) -> Matcher {
        let pattern = parse_pattern(pattern, is_start).unwrap();
        if is_start {
            Matcher { left: Some(pattern), right: None }
        } else {
            Matcher { left: None, right: Some(pattern) }
        }
    }

    fn address(index: usize, byte: u8) -> Address {
        let mut bytes = [0; 20];
        bytes[index] = byte;
        Address::from(bytes)
    }

    #[test]
    fn save_path() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let args: VanityArgs = VanityArgs::parse_from([
            "foundry-cli",
            "--starts-with",
            "00",
            "--save-path",
            tmp.path().to_str().unwrap(),
        ]);
        let wallet = args.run().unwrap();
        assert!(wallet.address().as_slice().starts_with(&[0]));
        let s = fs::read_to_string(tmp.path()).unwrap();
        let wallets: Wallets = serde_json::from_str(&s).unwrap();
        assert!(!wallets.wallets.is_empty());
    }

    #[test]
    fn malformed_wallet_file_is_not_overwritten() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let original = "{\"wallets\":[";
        fs::write(tmp.path(), original).unwrap();

        let err = save_wallet_to_file(&PrivateKeySigner::random(), tmp.path()).unwrap_err();

        assert!(err.to_string().contains("failed to parse wallet file"));
        assert_eq!(fs::read_to_string(tmp.path()).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn wallet_file_is_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("wallets.json");
        save_wallet_to_file(&PrivateKeySigner::random(), &path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        save_wallet_to_file(&PrivateKeySigner::random(), &path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn finds_keys_of_matching_addresses() {
        let matcher = Matcher {
            left: Some(parse_pattern("ab", true).unwrap()),
            right: Some(parse_pattern("c", false).unwrap()),
        };
        assert!(matcher.is_match(&find_vanity(&matcher, None).address()));
        assert!(matcher.is_match(&find_vanity(&matcher, Some(7)).address().create(7)));
    }

    #[test]
    fn parse_patterns() {
        // odd-length hex is matched case-insensitively as a regex
        assert!(matches!(parse_pattern("A", true).unwrap(), Pattern::Re(_)));
        assert!(single("A", true).is_match(&address(0, 0xa0)));
        assert!(single("A", false).is_match(&address(19, 0x0a)));
        assert!(single("0x9", true).is_match(&address(0, 0x90)));

        // 0x/0X prefixes are stripped from exact hex patterns
        for prefixed in ["0xdead", "0Xdead"] {
            let Pattern::Exact(bytes) = parse_pattern(prefixed, true).unwrap() else {
                panic!("expected an exact hex pattern");
            };
            assert_eq!(bytes, hex::decode("dead").unwrap());
        }
        let mut matching = [0; 20];
        matching[..2].copy_from_slice(&[0xde, 0xad]);
        assert!(single("0xdead", true).is_match(&Address::from(matching)));

        // regex patterns stay supported
        assert!(parse_pattern("a.c", true).is_ok());

        // exact suffixes match the end of the address only
        assert!(matches!(parse_pattern("00", false).unwrap(), Pattern::Exact(_)));
        assert!(single("00", false).is_match(&address(0, 0xff)));
        assert!(!single("00", false).is_match(&address(19, 0x01)));
        assert!(!single("dead", true).is_match(&address(19, 0xde)));
    }

    #[test]
    fn reject_invalid_patterns() {
        for (pattern, err) in [
            (&*"1".repeat(41), "Hex pattern must be less than 20 bytes"),
            ("0x", "Vanity pattern cannot be empty"),
            // non-hex chars can never appear in a hex address
            ("zzz", "Pattern contains non-hex characters and can never match"),
            ("foobar", "Pattern contains non-hex characters and can never match"),
        ] {
            assert_eq!(parse_pattern(pattern, true).unwrap_err().to_string(), err);
        }
    }

    #[test]
    fn hex_patterns_conflict_on_overlap() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        // Patterns that fit side by side, or agree where they overlap, can match together.
        for (start, end) in [
            ("00", "ff"),
            (&full[..20], &full[20..]),
            (&full[..21], &full[19..]),
            (full, full),
            ("0x0123456789ABCDEF0123", "0X3456789abcdef01234567"),
            // Regex patterns are left to the regex engine.
            (&*"0".repeat(21), &*format!("f{}", ".".repeat(19))),
        ] {
            assert!(!hex_patterns_conflict(start, end), "{start} {end}");
        }
        for (start, end) in [(&*"0".repeat(21), &*"f".repeat(20)), (full, "0")] {
            assert!(hex_patterns_conflict(start, end), "{start} {end}");
        }
    }
}
