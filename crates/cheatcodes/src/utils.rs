//! Implementations of [`Utilities`](spec::Group::Utilities) cheatcodes.

use crate::{
    Cheatcode, CheatcodesCore, CheatcodesExecutor, CheatsConfig, CheatsCtxt, Result, Vm::*,
    evm::touch_account,
};
use alloy_dyn_abi::{DynSolType, DynSolValue, Resolver, TypedData, eip712_parser::EncodeType};
use alloy_ens::namehash;
use alloy_primitives::{
    Address, B64, B256, Bytes, I256, U256, aliases::B32, keccak256, map::HashMap,
};
use alloy_rlp::{Encodable, decode_exact, encode_list};
use alloy_sol_types::SolValue;
use foundry_common::{TYPE_BINDING_PREFIX, fs};
use foundry_config::fs_permissions::FsAccessKind;
use foundry_evm_core::{constants::DEFAULT_CREATE2_DEPLOYER, evm::FoundryEvmNetwork};
use foundry_evm_fuzz::strategies::BoundMutator;
use proptest::prelude::Strategy;
use rand::{Rng, RngCore, seq::SliceRandom};
use std::{path::Path, sync::Arc};

/// Contains locations of traces ignored via cheatcodes.
///
/// The way we identify location in traces is by (node_idx, item_idx) tuple where node_idx is an
/// index of a call trace node, and item_idx is a value between 0 and `node.ordering.len()` where i
/// represents point after ith item, and 0 represents the beginning of the node trace.
#[derive(Debug, Default, Clone)]
pub struct IgnoredTraces {
    /// Mapping from (start_node_idx, start_item_idx) to (end_node_idx, end_item_idx) representing
    /// ranges of trace nodes to ignore.
    pub ignored: HashMap<(usize, usize), (usize, usize)>,
    /// Keeps track of (start_node_idx, start_item_idx) of the last `vm.pauseTracing` call.
    pub last_pause_call: Option<(usize, usize)>,
}

impl Cheatcode for labelCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { account, newLabel } = self;
        // Key by the chain the fork's RPC reports, which `vm.chainId` does not change, so it
        // matches the chain the script broadcasts to.
        if let Some(fork) = ccx.db().active_fork_info().and_then(|info| info.remote.as_ref()) {
            let chain_id = fork.context().execution_chain_id;
            ccx.state.chain_labels.insert((chain_id, *account), newLabel.clone());
        }
        Arc::make_mut(&mut ccx.state.core.labels).insert(*account, newLabel.clone());
        Ok(Default::default())
    }
}

impl Cheatcode for getLabelCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { account } = self;
        Ok(match state.labels.get(account) {
            Some(label) => label.abi_encode(),
            None => format!("unlabeled:{account}").abi_encode(),
        })
    }
}

impl Cheatcode for computeCreateAddressCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { nonce, deployer } = self;
        ensure!(*nonce <= U256::from(u64::MAX), "nonce must be less than 2^64");
        let mut input = Vec::new();
        encode_list::<&dyn Encodable, dyn Encodable>(&[deployer, &nonce.to::<u64>()], &mut input);
        Ok(hashed_address(state, &input).abi_encode())
    }
}

impl Cheatcode for computeCreate2Address_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { salt, initCodeHash, deployer } = self;
        Ok(create2_address(state, deployer, salt, initCodeHash).abi_encode())
    }
}

impl Cheatcode for computeCreate2Address_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { salt, initCodeHash } = self;
        let deployer = &DEFAULT_CREATE2_DEPLOYER;
        Ok(create2_address(state, deployer, salt, initCodeHash).abi_encode())
    }
}

impl Cheatcode for ensNamehashCall {
    fn apply_context_free(&self) -> Result {
        let Self { name } = self;
        Ok(namehash(name).abi_encode())
    }
}

impl Cheatcode for bound_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { current, min, max } = *self;
        let Some(mutated) = U256::bound(current, min, max, state.test_runner()) else {
            bail!("cannot bound {current} in [{min}, {max}] range")
        };
        Ok(mutated.abi_encode())
    }
}

impl Cheatcode for bound_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { current, min, max } = *self;
        let Some(mutated) = I256::bound(current, min, max, state.test_runner()) else {
            bail!("cannot bound {current} in [{min}, {max}] range")
        };
        Ok(mutated.abi_encode())
    }
}

impl Cheatcode for randomUint_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        if let Some(value) = state.replayed_random::<U256>(|_| true) {
            return value;
        }
        Ok(random_value(state, DynSolType::Uint(256)))
    }
}

impl Cheatcode for randomUint_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { min, max } = *self;
        ensure!(min <= max, "min must be less than or equal to max");
        if let Some(value) = state.replayed_random::<U256>(|value| (min..=max).contains(value)) {
            return value;
        }
        let exclusive_modulo = max - min;
        let mut random_number: U256 = state.rng().random();
        if exclusive_modulo != U256::MAX {
            let inclusive_modulo = exclusive_modulo + U256::ONE;
            random_number %= inclusive_modulo;
        }
        random_number += min;
        Ok(random_number.abi_encode())
    }
}

impl Cheatcode for randomUint_2Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { bits } = *self;
        let bits = random_bits(bits)?;
        if let Some(value) = state.replayed_random::<U256>(|value| value.bit_len() <= bits) {
            return value;
        }
        Ok(random_value(state, DynSolType::Uint(bits)))
    }
}

impl Cheatcode for randomAddressCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        if let Some(value) = state.replayed_random::<Address>(|_| true) {
            return value;
        }
        Ok(random_value(state, DynSolType::Address))
    }
}

impl Cheatcode for randomInt_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        if let Some(value) = state.replayed_random::<I256>(|_| true) {
            return value;
        }
        Ok(random_value(state, DynSolType::Int(256)))
    }
}

impl Cheatcode for randomInt_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { bits } = *self;
        let bits = random_bits(bits)?;
        if let Some(value) = state.replayed_random::<I256>(|value| value.bits() as usize <= bits) {
            return value;
        }
        Ok(random_value(state, DynSolType::Int(bits)))
    }
}

impl Cheatcode for randomBoolCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        if let Some(value) = state.replayed_random::<bool>(|_| true) {
            return value;
        }
        let rand_bool: bool = state.rng().random();
        Ok(rand_bool.abi_encode())
    }
}

impl Cheatcode for randomBytesCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { len } = *self;
        let len = usize::try_from(len)
            .map_err(|_| fmt_err!("bytes length cannot exceed {}", usize::MAX))?;
        if let Some(value) = state.replayed_random::<Bytes>(|bytes| bytes.len() == len) {
            return value;
        }
        let mut bytes = vec![0u8; len];
        state.rng().fill_bytes(&mut bytes);
        Ok(bytes.abi_encode())
    }
}

impl Cheatcode for randomBytes4Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        if let Some(value) = state.replayed_random::<B32>(|_| true) {
            return value;
        }
        let rand_u32 = state.rng().next_u32();
        Ok(B32::from(rand_u32).abi_encode())
    }
}

impl Cheatcode for randomBytes8Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        if let Some(value) = state.replayed_random::<B64>(|_| true) {
            return value;
        }
        let rand_u64 = state.rng().next_u64();
        Ok(B64::from(rand_u64).abi_encode())
    }
}

impl Cheatcode for pauseTracingCall {
    fn apply_full<FEN: FoundryEvmNetwork>(
        &self,
        ccx: &mut CheatsCtxt<'_, '_, FEN>,
        executor: &mut dyn CheatcodesExecutor<FEN>,
    ) -> Result {
        let Some(tracer) = executor.tracing_inspector() else {
            // No tracer -> nothing to pause
            return Ok(Default::default());
        };

        // If paused earlier, ignore the call
        if ccx.state.ignored_traces.last_pause_call.is_some() {
            return Ok(Default::default());
        }

        let cur_node = &tracer.traces().nodes().last().expect("no trace nodes");
        ccx.state.ignored_traces.last_pause_call = Some((cur_node.idx, cur_node.ordering.len()));

        Ok(Default::default())
    }
}

impl Cheatcode for resumeTracingCall {
    fn apply_full<FEN: FoundryEvmNetwork>(
        &self,
        ccx: &mut CheatsCtxt<'_, '_, FEN>,
        executor: &mut dyn CheatcodesExecutor<FEN>,
    ) -> Result {
        let Some(tracer) = executor.tracing_inspector() else {
            // No tracer -> nothing to unpause
            return Ok(Default::default());
        };

        let Some(start) = ccx.state.ignored_traces.last_pause_call.take() else {
            // Nothing to unpause
            return Ok(Default::default());
        };

        let node = &tracer.traces().nodes().last().expect("no trace nodes");
        ccx.state.ignored_traces.ignored.insert(start, (node.idx, node.ordering.len()));

        Ok(Default::default())
    }
}

impl Cheatcode for interceptInitcodeCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self {} = self;
        if state.intercept_next_create_call {
            bail!("vm.interceptInitcode() has already been called")
        }
        state.intercept_next_create_call = true;
        Ok(Default::default())
    }
}

impl Cheatcode for setArbitraryStorage_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { target } = self;
        state.arbitrary_storage().mark_arbitrary(target, false);

        Ok(Default::default())
    }
}

impl Cheatcode for setArbitraryStorage_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { target, overwrite } = self;
        state.arbitrary_storage().mark_arbitrary(target, *overwrite);

        Ok(Default::default())
    }
}

impl Cheatcode for copyStorageCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { from, to } = self;

        ensure!(
            !ccx.state.has_arbitrary_storage(to),
            "target address cannot have arbitrary storage"
        );

        let slots = ccx.loaded_storage(from);
        let state = ccx.evm.state_mut();
        state.account(from)?.warm();
        touch_account(state, *to)?;
        for slot in slots {
            let value = state.storage_slot_untracked(from, &slot)?;
            // The copied slot keeps the source slot's warmth.
            let is_warm = state.storage(from)?.is_warm(&slot);
            let mut copied = state.storage_slot(to, slot)?;
            if is_warm {
                copied.warm();
            }
            copied.set(value);
        }
        if let Some(arbitrary_storage) = &mut ccx.state.core.arbitrary_storage {
            arbitrary_storage.mark_copy(from, to);
        }

        Ok(Default::default())
    }
}

impl Cheatcode for sortCall {
    fn apply_context_free(&self) -> Result {
        let Self { array } = self;

        let mut sorted_values = array.clone();
        sorted_values.sort();

        Ok(sorted_values.abi_encode())
    }
}

impl Cheatcode for shuffleCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { array } = self;

        let mut shuffled_values = array.clone();
        let rng = state.rng();
        shuffled_values.shuffle(rng);

        Ok(shuffled_values.abi_encode())
    }
}

impl Cheatcode for setSeedCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { seed } = self;
        state.set_seed(*seed);
        Ok(Default::default())
    }
}

/// Draws an ABI-encoded random value of type `ty`.
fn random_value(state: &mut CheatcodesCore, ty: DynSolType) -> Vec<u8> {
    DynSolValue::type_strategy(&ty).new_tree(state.test_runner()).unwrap().current().abi_encode()
}

/// Returns the bit width of a random integer.
fn random_bits(bits: U256) -> Result<usize> {
    usize::try_from(bits)
        .ok()
        .filter(|bits| *bits <= 256)
        .ok_or_else(|| fmt_err!("number of bits cannot exceed 256"))
}

impl Cheatcode for eip712HashType_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { typeNameOrDefinition } = self;

        let type_def = get_canonical_type_def(typeNameOrDefinition, state)?;

        Ok(keccak256(type_def.as_bytes()).to_vec())
    }
}

impl Cheatcode for eip712HashType_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { bindingsPath, typeName } = self;

        let type_def = get_type_def_from_bindings(typeName, bindingsPath, &state.config)?;

        Ok(keccak256(type_def.as_bytes()).to_vec())
    }
}

impl Cheatcode for eip712HashStruct_0Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { typeNameOrDefinition, abiEncodedData } = self;

        let type_def = get_canonical_type_def(typeNameOrDefinition, state)?;
        let primary = &type_def[..type_def.find('(').unwrap_or(type_def.len())];

        get_struct_hash(primary, &type_def, abiEncodedData)
    }
}

impl Cheatcode for eip712HashStruct_1Call {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { bindingsPath, typeName, abiEncodedData } = self;

        let type_def = get_type_def_from_bindings(typeName, bindingsPath, &state.config)?;

        get_struct_hash(typeName, &type_def, abiEncodedData)
    }
}

impl Cheatcode for eip712HashTypedDataCall {
    fn apply_context_free(&self) -> Result {
        let Self { jsonData } = self;
        let typed_data: TypedData = serde_json::from_str(jsonData)?;
        let digest = typed_data.eip712_signing_hash()?;

        Ok(digest.to_vec())
    }
}

/// Returns EIP-712 canonical type definition from the provided string type representation or type
/// name. If type name provided, then it looks up bindings from file generated by `forge bind-json`.
fn get_canonical_type_def(name_or_def: &String, state: &mut CheatcodesCore) -> Result<String> {
    let type_def = if name_or_def.contains('(') {
        // If the input contains '(', it must be the type definition.
        EncodeType::parse(name_or_def).and_then(|parsed| parsed.canonicalize())?
    } else {
        // Otherwise, it must be the type name.
        get_type_def_from_bindings(name_or_def, &state.config.bind_json_path, &state.config)?
    };

    Ok(type_def)
}

/// Returns the EIP-712 type definition from the bindings in the provided path, if it may be read.
fn get_type_def_from_bindings(
    name: &String,
    path: impl AsRef<Path>,
    config: &CheatsConfig,
) -> Result<String> {
    let path = config.ensure_path_allowed(path, FsAccessKind::Read)?;
    let root = &config.root;
    let content = fs::read_to_string(&path)?;

    let type_defs: HashMap<&str, &str> = content
        .lines()
        .filter_map(|line| {
            let relevant = line.trim().strip_prefix(TYPE_BINDING_PREFIX)?;
            let (name, def) = relevant.split_once('=')?;
            Some((name.trim(), def.trim().strip_prefix('"')?.strip_suffix("\";")?))
        })
        .collect();

    match type_defs.get(name.as_str()) {
        Some(value) => Ok(value.to_string()),
        None => {
            let bindings =
                type_defs.keys().map(|k| format!(" - {k}")).collect::<Vec<String>>().join("\n");

            bail!(
                "'{}' not found in '{}'.{}",
                name,
                path.strip_prefix(root).unwrap_or(&path).to_string_lossy(),
                if bindings.is_empty() {
                    String::new()
                } else {
                    format!("\nAvailable bindings:\n{bindings}\n")
                }
            );
        }
    }
}

/// Returns the EIP-712 struct hash for provided name, definition and ABI encoded data.
fn get_struct_hash(primary: &str, type_def: &String, abi_encoded_data: &Bytes) -> Result {
    let mut resolver = Resolver::default();

    // Populate the resolver by ingesting the canonical type definition, and then get the
    // corresponding `DynSolType` of the primary type.
    resolver
        .ingest_string(type_def)
        .map_err(|e| fmt_err!("Resolver failed to ingest type definition: {e}"))?;

    let resolved_sol_type = resolver
        .resolve(primary)
        .map_err(|e| fmt_err!("Failed to resolve EIP-712 primary type '{primary}': {e}"))?;

    // ABI-decode the bytes into `DynSolValue::CustomStruct`.
    let sol_value = resolved_sol_type.abi_decode(abi_encoded_data.as_ref()).map_err(|e| {
        fmt_err!("Failed to ABI decode using resolved_sol_type directly for '{primary}': {e}.")
    })?;

    // Use the resolver to properly encode the data.
    let encoded_data: Vec<u8> = resolver
        .encode_data(&sol_value)
        .map_err(|e| fmt_err!("Failed to EIP-712 encode data for struct '{primary}': {e}"))?
        .ok_or_else(|| fmt_err!("EIP-712 data encoding returned 'None' for struct '{primary}'"))?;

    // Compute the type hash of the primary type.
    let type_hash = resolver
        .type_hash(primary)
        .map_err(|e| fmt_err!("Failed to compute typeHash for EIP712 type '{primary}': {e}"))?;

    // Compute the struct hash of the concatenated type hash and encoded data.
    Ok(keccak256([type_hash.as_slice(), &encoded_data].concat()).to_vec())
}

impl Cheatcode for toRlpCall {
    fn apply_context_free(&self) -> Result {
        let Self { data } = self;

        Ok(Bytes::from(alloy_rlp::encode(data)).abi_encode())
    }
}

impl Cheatcode for fromRlpCall {
    fn apply_context_free(&self) -> Result {
        let Self { rlp } = self;

        let decoded: Vec<Bytes> =
            decode_exact(rlp).map_err(|e| fmt_err!("Failed to decode RLP: {e}"))?;

        Ok(decoded.abi_encode())
    }
}

/// Returns the address of the contract that `deployer` creates with CREATE2.
fn create2_address(
    state: &mut CheatcodesCore,
    deployer: &Address,
    salt: &B256,
    init_code_hash: &B256,
) -> Address {
    let input = [&[0xff], deployer.as_slice(), salt.as_slice(), init_code_hash.as_slice()].concat();
    hashed_address(state, &input)
}

/// Returns the address that the Keccak hash of `input` ends with, and keeps the input for the
/// symbolic tests that compare the address with others.
fn hashed_address(state: &mut CheatcodesCore, input: &[u8]) -> Address {
    let hash = keccak256(input);
    state.record_setup_keccak(hash, input);
    Address::from_word(hash)
}
