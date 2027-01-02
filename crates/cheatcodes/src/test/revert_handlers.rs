use crate::{Error, Result};
use alloy_primitives::{Address, Bytes, hex};
use alloy_sol_types::{SolError, SolValue};
use evm2::interpreter::InstrStop;
use foundry_common::ContractsByArtifact;
use foundry_evm_core::decode::RevertDecoder;
use spec::Vm;

use super::{
    assume::{AcceptableRevertParameters, AssumeNoRevert},
    expect::ExpectedRevert,
};

/// For some cheatcodes we may internally change the status of the call, i.e. in `expectRevert`.
/// Solidity will see a successful call and attempt to decode the return data. Therefore, we need
/// to populate the return with dummy bytes so the decode doesn't fail.
///
/// 8192 bytes was arbitrarily chosen because it is long enough for return values up to 256 words in
/// size.
pub static DUMMY_CALL_OUTPUT: Bytes = Bytes::from_static(&[0u8; 8192]);

/// Same reasoning as [DUMMY_CALL_OUTPUT], but for creates.
pub const DUMMY_CREATE_ADDRESS: Address = Address::with_last_byte(1);

/// The reverter, reason and matching mode that `handle_revert` checks a revert against.
struct RevertParameters<'a> {
    reverter: Option<Address>,
    reason: Option<&'a [u8]>,
    partial_match: bool,
}

/// How a revert differs from the one that [`RevertParameters`] describe.
enum RevertMismatch {
    /// Another account reverted.
    Reverter { actual: Address, expected: Address },
    /// The call reverted without data.
    NoData,
    /// The revert has this other reason.
    Reason(Vec<u8>),
}

/// Core logic for handling reverts that may or may not be expected (or assumed).
fn handle_revert(
    is_cheatcode: bool,
    revert_params: &RevertParameters<'_>,
    status: InstrStop,
    retdata: &Bytes,
    known_contracts: &Option<ContractsByArtifact>,
    reverter: Option<&Address>,
) -> Result<(), Error> {
    let actual_reason = match match_revert(is_cheatcode, revert_params, status, retdata, reverter) {
        Ok(()) => return Ok(()),
        Err(RevertMismatch::Reverter { actual, expected }) => {
            bail!("Reverter != expected reverter: {actual} != {expected}")
        }
        Err(RevertMismatch::NoData) => bail!("call reverted as expected, but without data"),
        Err(RevertMismatch::Reason(actual_reason)) => actual_reason,
    };
    let expected_reason = revert_params.reason.unwrap_or_default();

    let (actual, expected) = if let Some(contracts) = known_contracts {
        let decoder = RevertDecoder::new().with_abis(contracts.values().map(|c| &c.abi));
        (
            &decoder.decode(actual_reason.as_slice(), Some(status)),
            &decoder.decode(expected_reason, Some(status)),
        )
    } else {
        (&stringify(&actual_reason), &stringify(expected_reason))
    };

    // Lossy decoding can render distinct payloads identically; append the raw data to
    // disambiguate. Note that `retdata` is the original revert data, unlike `actual_reason`,
    // which may have been synthesized from the status or unwrapped by `decode_revert`.
    if expected == actual {
        bail!(
            "Error != expected error: {actual} (raw {}) != {expected} (raw {})",
            hex::encode_prefixed(retdata),
            hex::encode_prefixed(expected_reason)
        );
    }

    Err(fmt_err!("Error != expected error: {} != {}", actual, expected))
}

/// Checks a revert against `revert_params`.
fn match_revert(
    is_cheatcode: bool,
    revert_params: &RevertParameters<'_>,
    status: InstrStop,
    retdata: &Bytes,
    reverter: Option<&Address>,
) -> Result<(), RevertMismatch> {
    // If expected reverter address is set then check it matches the actual reverter.
    if let (Some(expected_reverter), Some(&actual_reverter)) = (revert_params.reverter, reverter)
        && expected_reverter != actual_reverter
    {
        return Err(RevertMismatch::Reverter {
            actual: actual_reverter,
            expected: expected_reverter,
        });
    }

    // If None, accept any revert.
    let Some(expected_reason) = revert_params.reason else {
        return Ok(());
    };

    let actual_revert = if retdata.is_empty() && !expected_reason.is_empty() {
        if status == InstrStop::Revert {
            return Err(RevertMismatch::NoData);
        }
        RevertDecoder::new().decode(retdata, Some(status)).into_bytes()
    } else {
        retdata.to_vec()
    };

    // Compare only the first 4 bytes if partial match.
    if revert_params.partial_match
        && let (Some(actual_prefix), Some(expected_prefix)) =
            (actual_revert.get(..4), expected_reason.get(..4))
        && actual_prefix == expected_prefix
    {
        return Ok(());
    }

    // Compare complete payloads before decoding, which may ignore trailing ABI data.
    if actual_revert == expected_reason {
        return Ok(());
    }

    // Unwrap string errors for legacy raw-message matching.
    let actual_reason = decode_revert(actual_revert);

    if actual_reason == expected_reason
        || (is_cheatcode && memchr::memmem::find(&actual_reason, expected_reason).is_some())
    {
        return Ok(());
    }

    Err(RevertMismatch::Reason(actual_reason))
}

pub(crate) fn handle_assume_no_revert(
    assume_no_revert: &AssumeNoRevert,
    status: InstrStop,
    retdata: &Bytes,
) -> Result<()> {
    // if a generic AssumeNoRevert, return Ok(). Otherwise, iterate over acceptable reasons and try
    // to match against any, otherwise, return an Error with the revert data
    let matches = |reason: &AcceptableRevertParameters| {
        let params = RevertParameters {
            reverter: reason.reverter,
            reason: Some(&reason.reason),
            partial_match: reason.partial_match,
        };
        match_revert(false, &params, status, retdata, assume_no_revert.reverted_by.as_ref()).is_ok()
    };
    if assume_no_revert.reasons.is_empty() || assume_no_revert.reasons.iter().any(matches) {
        Ok(())
    } else {
        Err(retdata.clone().into())
    }
}

pub(crate) fn handle_expect_revert(
    is_cheatcode: bool,
    is_create: bool,
    internal_expect_revert: bool,
    expected_revert: &ExpectedRevert,
    status: InstrStop,
    retdata: Bytes,
    known_contracts: &Option<ContractsByArtifact>,
) -> Result<(Option<Address>, Bytes)> {
    let success_return = || {
        if is_create {
            (Some(DUMMY_CREATE_ADDRESS), Bytes::new())
        } else {
            (None, DUMMY_CALL_OUTPUT.clone())
        }
    };

    // Check depths if it's not an expect cheatcode call and if internal expect reverts not enabled.
    if !is_cheatcode && !internal_expect_revert {
        ensure!(
            expected_revert.max_depth > expected_revert.depth,
            "call didn't revert at a lower depth than cheatcode call depth"
        );
    }

    let revert_params = RevertParameters {
        reverter: expected_revert.reverter,
        reason: expected_revert.reason.as_deref().map(|reason| &reason[..]),
        partial_match: expected_revert.partial_match,
    };

    if expected_revert.count == 0 {
        // If no specific reason or reverter is expected, we just check if it reverted
        if expected_revert.reverter.is_none() && expected_revert.reason.is_none() {
            ensure!(status.is_success(), "call reverted when it was expected not to revert");
            return Ok(success_return());
        }

        // If we expect no reverts with a specific reason/reverter, but got a revert,
        // we need to check if it matches our criteria
        if status.is_success() {
            // No revert occurred, which is what we expected
            Ok(success_return())
        } else {
            // We got a revert, but we expected 0 reverts
            // We need to check if this revert matches our expected criteria
            let decoded_revert = decode_revert(retdata.to_vec());
            let expected_reason = revert_params.reason;
            let reason_match = expected_reason.map(|reason| decoded_revert == reason);
            let reverter_match = expected_revert
                .reverter
                .map(|reverter| expected_revert.reverted_by == Some(reverter));

            match (reason_match, reverter_match) {
                (Some(true), Some(true)) => Err(fmt_err!(
                    "expected 0 reverts with reason: {}, from address: {}, but got one",
                    stringify(expected_reason.unwrap_or_default()),
                    expected_revert.reverter.unwrap()
                )),
                (Some(true), None) => Err(fmt_err!(
                    "expected 0 reverts with reason: {}, but got one",
                    stringify(expected_reason.unwrap_or_default())
                )),
                (None, Some(true)) => Err(fmt_err!(
                    "expected 0 reverts from address: {}, but got one",
                    expected_revert.reverter.unwrap()
                )),
                _ => {
                    // The revert doesn't match our criteria, which means it's a different revert
                    // For expectRevert with count=0, any revert should fail the test
                    // Provide more specific error messages based on what was expected
                    if let Some(reverter) = expected_revert.reverter {
                        if expected_revert.reason.is_some() {
                            Err(fmt_err!(
                                "call reverted with '{}' from {}, but expected 0 reverts with reason '{}' from {}",
                                stringify(&decoded_revert),
                                expected_revert.reverted_by.unwrap_or_default(),
                                stringify(expected_reason.unwrap_or_default()),
                                reverter
                            ))
                        } else {
                            Err(fmt_err!(
                                "call reverted with '{}' from {}, but expected 0 reverts from {}",
                                stringify(&decoded_revert),
                                expected_revert.reverted_by.unwrap_or_default(),
                                reverter
                            ))
                        }
                    } else {
                        Err(fmt_err!(
                            "call reverted with '{}' when it was expected not to revert",
                            stringify(&decoded_revert)
                        ))
                    }
                }
            }
        }
    } else {
        ensure!(!status.is_success(), "next call did not revert as expected");

        handle_revert(
            is_cheatcode,
            &revert_params,
            status,
            &retdata,
            known_contracts,
            expected_revert.reverted_by.as_ref(),
        )?;
        Ok(success_return())
    }
}

/// Returns the error that a call reverting with `retdata`, first failing in `reverted_by`, ends
/// with when it does not meet a `vm.expectRevert` of `reason` from `reverter`, or `None` when it
/// meets it. With `partial_match`, only the first 4 bytes of `reason` are compared.
pub fn expect_revert_mismatch(
    reason: Option<&[u8]>,
    partial_match: bool,
    reverter: Option<Address>,
    reverted_by: Option<Address>,
    status: InstrStop,
    retdata: &Bytes,
    known_contracts: &Option<ContractsByArtifact>,
) -> Option<Error> {
    let expected = RevertParameters { reason, partial_match, reverter };
    handle_revert(false, &expected, status, retdata, known_contracts, reverted_by.as_ref()).err()
}

fn stringify(data: &[u8]) -> String {
    if let Ok(s) = String::abi_decode(data) {
        return s;
    }
    if data.is_ascii() {
        return std::str::from_utf8(data).unwrap().to_owned();
    }
    hex::encode_prefixed(data)
}

fn decode_revert(revert: Vec<u8>) -> Vec<u8> {
    if matches!(
        revert.first_chunk::<4>().copied(),
        Some(Vm::CheatcodeError::SELECTOR | alloy_sol_types::Revert::SELECTOR)
    ) && let Ok(decoded) = Vec::<u8>::abi_decode(&revert[4..])
    {
        return decoded;
    }
    revert
}
