//! Helper for resolving env vars

use regex::Regex;
use std::{env, env::VarError, fmt, sync::LazyLock};

/// A regex that matches `${val}` placeholders
pub static RE_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)(?P<outer>\$\{\s*(?P<inner>.*?)\s*})").unwrap());

/// Error when we failed to resolve an env var
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvedEnvVarError {
    /// The unresolved input string
    pub unresolved: String,
    /// Var that couldn't be resolved
    pub var: String,
    /// the `env::var` error
    pub source: VarError,
}

impl UnresolvedEnvVarError {
    /// Tries to resolve a value
    pub fn try_resolve(&self) -> Result<String, Self> {
        interpolate(&self.unresolved)
    }
}

impl fmt::Display for UnresolvedEnvVarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The unresolved input is omitted because it can contain literal credentials.
        write!(f, "environment variable `{}` ", self.var)?;
        f.write_str(match self.source {
            VarError::NotPresent => "not found",
            VarError::NotUnicode(_) => "is not valid unicode",
        })
    }
}

impl std::error::Error for UnresolvedEnvVarError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Replaces all Env var placeholders in the input string with the values they hold
pub fn interpolate(input: &str) -> Result<String, UnresolvedEnvVarError> {
    let mut res = String::with_capacity(input.len());
    let mut last_end = 0;

    // copy the input and replace each placeholder at its own position, so that a value that
    // contains `${var}` itself is never matched
    for caps in RE_PLACEHOLDER.captures_iter(input) {
        let outer = caps.name("outer").unwrap();
        let var = &caps["inner"];
        let value = env::var(var).map_err(|source| UnresolvedEnvVarError {
            unresolved: input.to_string(),
            var: var.to_string(),
            source,
        })?;

        res.push_str(&input[last_end..outer.start()]);
        res.push_str(&value);
        last_end = outer.end();
    }
    res.push_str(&input[last_end..]);
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_find_placeholder() {
        let val = "https://eth-mainnet.alchemyapi.io/v2/346273846238426342";
        assert!(!RE_PLACEHOLDER.is_match(val));

        let val = "${RPC_ENV}";
        assert!(RE_PLACEHOLDER.is_match(val));

        let val = "https://eth-mainnet.alchemyapi.io/v2/${API_KEY}";
        assert!(RE_PLACEHOLDER.is_match(val));

        let cap = RE_PLACEHOLDER.captures(val).unwrap();
        assert_eq!(cap.name("outer").unwrap().as_str(), "${API_KEY}");
        assert_eq!(cap.name("inner").unwrap().as_str(), "API_KEY");
    }

    #[test]
    fn interpolate_keeps_placeholders_in_values() {
        let outer = "_CONFIG_INTERPOLATE_OUTER";
        let inner = "_CONFIG_INTERPOLATE_INNER";
        let outer_value = format!("${{{inner}}}");
        unsafe {
            env::set_var(outer, &outer_value);
            env::set_var(inner, "x");
        }

        // The value of `outer` is copied as is, and the later `${inner}` is still replaced.
        let res = interpolate(&format!("a ${{{outer}}} b ${{ {inner} }} c ${{{inner}}} d"));

        unsafe {
            env::remove_var(outer);
            env::remove_var(inner);
        }
        assert_eq!(res.unwrap(), format!("a {outer_value} b x c x d"));
    }

    #[test]
    fn unresolved_error_omits_input() {
        let err = interpolate(
            "https://user:synthetic-password@rpc.invalid/${FOUNDRY_TEST_UNSET_A}/${FOUNDRY_TEST_UNSET_B}",
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "environment variable `FOUNDRY_TEST_UNSET_A` not found");
    }
}
