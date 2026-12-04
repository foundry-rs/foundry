use alloy_primitives::{
    Address, B256, U256, keccak256,
    map::{B256HashMap, Entry, HashMap},
};
use core::{
    fmt,
    hash::{Hash, Hasher},
    mem,
};
use evm2::{
    EvmTypesHost, Inspector, InspectorConfig, OpcodeSet,
    interpreter::{Interpreter, Message, MessageResult, op as opcode},
};
use foundry_evm_core::{
    edgecov::{InstrumentedEdgeHit, MAX_CMP_LOG_SITES, MAX_CMP_OBSERVATIONS_PER_SITE},
    utils::opcodes,
};
use std::sync::{Arc, PoisonError, RwLock};

pub use foundry_evm_core::edgecov::CmpOperands;

/// Default capacity for the hitcount buffer.
pub const MAX_EDGE_COUNT: usize = 65536;

/// Edge coverage collection kind.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EdgeCovKind {
    /// Assign dense monotonically-increasing indices to unique edges.
    #[default]
    CollisionFree,
    /// Preserve the legacy fixed-size hash ID calculation.
    Hash,
}

/// Configuration for [`EdgeCovInspector`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EdgeCovConfig {
    /// Which edge coverage representation should be collected.
    pub kind: EdgeCovKind,
    /// Whether call-frame depth should be included in the edge identity.
    pub include_call_depth: bool,
}

impl EdgeCovConfig {
    /// Creates a new edge coverage configuration.
    pub const fn new(kind: EdgeCovKind, include_call_depth: bool) -> Self {
        Self { kind, include_call_depth }
    }

    /// Legacy fixed-size hash ID configuration.
    pub const fn legacy_hash_ids() -> Self {
        Self::new(EdgeCovKind::Hash, false)
    }
}

impl Default for EdgeCovConfig {
    fn default() -> Self {
        Self::new(EdgeCovKind::CollisionFree, false)
    }
}

/// Identity of a control-flow edge: the jump at `pc` in the code with hash `code_hash` to
/// `jump_dest`, optionally split by call depth.
///
/// Edges belong to the executing code, not to the account that runs it: the same code deployed
/// at several addresses, or reached through `DELEGATECALL`, shares its edges, so deploying
/// another instance of a contract does not count as new coverage. Runtime code that a constructor
/// deployed with immutables is keyed by the code it copied them into, so deploying a contract
/// with other immutables takes the same edges: when a constructor returns the code it copied
/// from its initcode with only `PUSH32` operands that are zero there changed, which is how solc
/// leaves room for immutables, or with data appended, as Vyper stores them, that code and any
/// other code of its length that differs from it only in those operands or in the bytes after
/// the copied code are keyed by the hash of the copied code, except that jumps in or into the
/// bytes after the copied code keep the code's own hash, so code that differs there never shares
/// their edges. Other runtime code that differs between deployments still has its own edges.
///
/// A constructor is keyed by the hash of its initcode before the lowest offset it copies from it.
/// Solidity and Vyper constructors copy their arguments and runtime code, which follow their own
/// code, so deploying a contract with other arguments takes the same edges, while constructors
/// with different code keep their own. Until a constructor copies from its initcode, such as when
/// it reverts first, it is keyed by the hash of its initcode up to the end of the last solc
/// metadata in it, which precedes the arguments, else of its whole initcode. One that
/// reverts before copying its runtime code keeps the key of the lowest offset that it, or another
/// run of the same initcode in this execution, copied from.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct EdgeKey {
    pub code_hash: B256,
    pub depth: Option<usize>,
    pub pc: usize,
    pub jump_dest: U256,
}

impl Hash for EdgeKey {
    /// Hashes a 24-byte digest of the key instead of all 88 bytes.
    ///
    /// The map that counts hits is probed once per executed `JUMP` and `JUMPI`, so the hash is
    /// on the hot path of every coverage-guided run. Equal keys still hash equal because the
    /// digest is a function of the key; the fields it leaves out only take part in equality.
    /// Eight bytes of the code hash separate distinct contracts, the jump source and
    /// destination separate edges within a contract, and the rotated depth keeps same-edge keys at
    /// different depths apart when depth is part of the identity.
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let code = u64::from_be_bytes(self.code_hash.0[24..].try_into().unwrap());
        let depth = self.depth.map_or(0, |depth| (depth as u64).rotate_left(48));
        state.write_u64(code);
        state.write_u64(self.pc as u64 ^ depth);
        state.write_u64(self.jump_dest.as_limbs()[0]);
    }
}

impl EdgeKey {
    fn new(code_hash: B256, depth: usize, pc: usize, jump_dest: U256, include_depth: bool) -> Self {
        Self { code_hash, depth: include_depth.then_some(depth), pc, jump_dest }
    }
}

/// An [`EdgeKey`] in 64 bits: the index of its code among those of the execution, its depth,
/// its pc and its jump destination.
///
/// The map that counts hits is probed once per executed `JUMP` and `JUMPI`, and most hits of a
/// call insert a new edge, so its entries are 16 bytes instead of the 96 of an [`EdgeKey`] entry.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct PackedEdge(u64);

impl PackedEdge {
    const CODE_BITS: u32 = 12;
    const DEPTH_BITS: u32 = 12;
    const PC_BITS: u32 = 20;

    /// Packs an edge, if every part fits its bits. Code is far smaller than the pc range, so only
    /// an invalid jump destination or an unusual number of distinct codes does not fit.
    #[inline]
    const fn new(code: usize, depth: usize, pc: usize, jump_dest: U256) -> Option<Self> {
        let [dest, 0, 0, 0] = jump_dest.into_limbs() else { return None };
        if code >> Self::CODE_BITS != 0
            || depth >> Self::DEPTH_BITS != 0
            || pc >> Self::PC_BITS != 0
            || dest >> Self::PC_BITS != 0
        {
            return None;
        }
        let high = (code << Self::DEPTH_BITS | depth) as u64;
        Some(Self((high << Self::PC_BITS | pc as u64) << Self::PC_BITS | dest))
    }

    /// Returns the edge this was packed from, given the code hashes of the execution.
    fn key(self, codes: &[B256], include_depth: bool) -> EdgeKey {
        let mask = |bits: u32| (1 << bits) - 1;
        let dest = self.0 & mask(Self::PC_BITS);
        let pc = (self.0 >> Self::PC_BITS) & mask(Self::PC_BITS);
        let depth = (self.0 >> (2 * Self::PC_BITS)) & mask(Self::DEPTH_BITS);
        let code = self.0 >> (2 * Self::PC_BITS + Self::DEPTH_BITS);
        EdgeKey {
            code_hash: codes[code as usize],
            depth: include_depth.then_some(depth as usize),
            pc: pc as usize,
            jump_dest: U256::from(dest),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct EdgeIndexMap {
    edge_indices: HashMap<EdgeKey, usize>,
    next_index: usize,
}

impl EdgeIndexMap {
    #[inline]
    pub fn edge_index(&mut self, edge: EdgeKey) -> usize {
        match self.edge_indices.entry(edge) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let index = self.next_index;
                self.next_index += 1;
                entry.insert(index);
                index
            }
        }
    }

    pub const fn edge_count(&self) -> usize {
        self.next_index
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EdgeCovHit {
    pub edge: EdgeKey,
    pub count: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EdgeCoverage {
    Hash(Vec<u8>),
    CollisionFree(Vec<EdgeCovHit>),
    /// Hits of compiler-instrumented edges, keyed by their dense compiler-assigned IDs.
    Instrumented(Vec<InstrumentedEdgeHit>),
}

impl EdgeCoverage {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Hash(hitcount) => hitcount.iter().all(|&count| count == 0),
            Self::CollisionFree(hits) => hits.is_empty(),
            Self::Instrumented(hits) => hits.is_empty(),
        }
    }
}

/// An `Inspector` that tracks [edge coverage](https://clang.llvm.org/docs/SanitizerCoverage.html#edge-coverage).
/// Covered edges will not wrap to zero e.g. a loop edge hit more than 255 will still be retained.
///
/// Also tracks comparison operands for CmpLog-style guided fuzzing.
// see https://github.com/AFLplusplus/AFLplusplus/blob/5777ceaf23f48ae4ceae60e4f3a79263802633c6/instrumentation/afl-llvm-pass.so.cc#L810-L829
#[derive(Clone)]
pub struct EdgeCovInspector {
    /// Map of hitcounts that can be diffed against to determine if new coverage was reached.
    hitcount: Vec<u8>,
    /// Configuration for edge ID generation.
    config: EdgeCovConfig,
    /// Whether to collect edge hits. Comparison-only consumers keep this off to avoid affecting
    /// the active coverage guidance source.
    collect_edges: bool,
    /// Per-execution dense edge hitcounts, by [`PackedEdge`]. Stable IDs are assigned by the
    /// corpus history owner.
    dense_hitcount: HashMap<PackedEdge, u8>,
    /// Per-execution hitcounts of the edges that do not fit a [`PackedEdge`].
    wide_hitcount: HashMap<EdgeKey, u8>,
    /// Hashes of the code of the frames that hit an edge in this execution. A [`PackedEdge`]
    /// holds the index of its code.
    codes: Vec<B256>,
    /// Index in `codes` of each code hash, for the hits that do not come from the latest one.
    code_indices: B256HashMap<usize>,
    /// Index in `codes` of the code hash of the latest hit.
    last_code: usize,
    /// By the hash of its initcode, the lowest offset each constructor of this execution copied
    /// from, else the initcode length, the size of that copy, else zero, and its key: the hash of
    /// the initcode before that offset, or before the end of its solc metadata until it copies,
    /// see [`EdgeKey`].
    constructors: B256HashMap<(usize, usize, B256)>,
    /// Hitcounts of constructor edges by initcode hash, kept apart from those of runtime code and
    /// keyed when the coverage is taken because a constructor's key can change until then.
    constructor_hits: HashMap<EdgeKey, u8>,
    /// The code that deployments patched immutables into, shared by the clones of this inspector
    /// so that a contract deployed in one call keeps its key in later ones.
    deployments: Arc<RwLock<Deployments>>,
    /// The latest runtime code hash and its key, see [`Deployments::key`].
    last_runtime: (B256, RuntimeKey),
    /// Comparison operand log for CmpLog-style guided fuzzing.
    cmp_log: Option<Vec<CmpOperands>>,
    cmp_site_counts: HashMap<CmpSiteKey, u8>,
    /// Operands of the last `SUB`, logged when the next `JUMPI` branches on its result.
    last_sub: Option<CmpOperands>,
}

impl fmt::Debug for EdgeCovInspector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EdgeCovInspector")
            .field("capacity", &self.hitcount.len())
            .field("edges", &self.edge_count())
            .field("config", &self.config)
            .field("collect_edges", &self.collect_edges)
            .finish()
    }
}

impl EdgeCovInspector {
    /// Create a new `EdgeCovInspector` with default configuration and capacity.
    pub fn new() -> Self {
        Self::with_config(EdgeCovConfig::default())
    }

    /// Create a new `EdgeCovInspector` with comparison operand logging enabled.
    pub fn with_cmp_log() -> Self {
        let mut inspector = Self::new();
        inspector.enable_cmp_log(true);
        inspector
    }

    /// Create a comparison-operand inspector without collecting EVM edge hits.
    pub fn with_cmp_log_only() -> Self {
        let mut inspector = Self::new();
        inspector.collect_edges = false;
        inspector.enable_cmp_log(true);
        inspector
    }

    /// Create a new `EdgeCovInspector` with the given configuration.
    ///
    /// [`EdgeCovKind::Hash`] preallocates a fixed-size bitmap;
    /// [`EdgeCovKind::CollisionFree`] grows its dense map on demand.
    pub fn with_config(config: EdgeCovConfig) -> Self {
        let hitcount = match config.kind {
            EdgeCovKind::Hash => vec![0; MAX_EDGE_COUNT],
            EdgeCovKind::CollisionFree => Vec::new(),
        };
        Self {
            hitcount,
            config,
            collect_edges: true,
            dense_hitcount: HashMap::default(),
            wide_hitcount: HashMap::default(),
            codes: Vec::new(),
            code_indices: B256HashMap::default(),
            last_code: 0,
            constructors: B256HashMap::default(),
            constructor_hits: HashMap::default(),
            deployments: Arc::default(),
            last_runtime: Default::default(),
            cmp_log: None,
            cmp_site_counts: HashMap::default(),
            last_sub: None,
        }
    }

    /// Set whether to collect comparison operand logs.
    pub fn enable_cmp_log(&mut self, yes: bool) {
        if yes {
            self.cmp_log.get_or_insert_with(|| Vec::with_capacity(MAX_CMP_LOG_SITES));
        } else {
            self.cmp_log = None;
            self.cmp_site_counts.clear();
            self.last_sub = None;
        }
    }

    /// Reset the hitcount to zero and clear the comparison log.
    pub fn reset(&mut self) {
        match self.config.kind {
            EdgeCovKind::CollisionFree => {
                self.dense_hitcount.clear();
                self.wide_hitcount.clear();
                self.codes.clear();
                self.code_indices.clear();
                self.last_code = 0;
            }
            EdgeCovKind::Hash => self.hitcount.fill(0),
        }
        self.constructors.clear();
        self.constructor_hits.clear();
        if let Some(cmp_log) = &mut self.cmp_log {
            cmp_log.clear();
        }
        self.cmp_site_counts.clear();
        self.last_sub = None;
    }

    /// Get an immutable reference to the comparison operand log.
    pub const fn get_cmp_log(&self) -> &[CmpOperands] {
        match &self.cmp_log {
            Some(cmp_log) => cmp_log.as_slice(),
            None => &[],
        }
    }

    /// Consume the inspector and take ownership of both the hitcount and comparison log.
    pub fn into_parts(mut self) -> (EdgeCoverage, Vec<CmpOperands>) {
        let cmp_log = self.cmp_log.take().unwrap_or_default();
        (self.into(), cmp_log)
    }

    /// Number of unique collision-free edges discovered so far.
    pub fn edge_count(&self) -> usize {
        self.dense_hitcount.len() + self.wide_hitcount.len()
    }

    /// Mark the edge `(code_hash, depth, pc, jump_dest)` as hit.
    fn store_hit(&mut self, code_hash: B256, depth: usize, pc: usize, jump_dest: U256) {
        if !self.collect_edges {
            return;
        }

        let edge_id = match self.config.kind {
            EdgeCovKind::CollisionFree => {
                self.store_dense_hit(code_hash, depth, pc, jump_dest);
                return;
            }
            EdgeCovKind::Hash => self.hash_edge_id(code_hash, depth, pc, jump_dest),
        };
        self.hitcount[edge_id] = self.hitcount[edge_id].wrapping_add(1).max(1);
    }

    fn store_dense_hit(&mut self, code_hash: B256, depth: usize, pc: usize, jump_dest: U256) {
        let include_depth = self.config.include_call_depth;
        let index = self.code_index(code_hash);
        let packed_depth = if include_depth { depth } else { 0 };
        let count = match PackedEdge::new(index, packed_depth, pc, jump_dest) {
            Some(edge) => self.dense_hitcount.entry(edge).or_default(),
            None => {
                let key = EdgeKey::new(code_hash, depth, pc, jump_dest, include_depth);
                self.wide_hitcount.entry(key).or_default()
            }
        };
        *count = count.wrapping_add(1).max(1);
    }

    /// Returns the index of `code_hash` in the code hashes of this execution, adding it if
    /// needed.
    ///
    /// Consecutive hits mostly come from the same frame, so this compares the latest code hash
    /// first and looks the others up by hash, which stays constant per hit when an execution
    /// visits many contracts.
    #[inline]
    fn code_index(&mut self, code_hash: B256) -> usize {
        if self.codes.get(self.last_code) != Some(&code_hash) {
            self.last_code = self.other_code_index(code_hash);
        }
        self.last_code
    }

    /// Returns the index of a code hash that is not the latest one, adding it if needed.
    fn other_code_index(&mut self, code_hash: B256) -> usize {
        let next = self.codes.len();
        *self.code_indices.entry(code_hash).or_insert_with(|| {
            self.codes.push(code_hash);
            next
        })
    }

    /// Marks a jump as hit, deferring the hits of constructors.
    fn store_jump(&mut self, is_create: bool, code: B256, depth: usize, pc: usize, dest: U256) {
        if is_create && self.collect_edges {
            let key = EdgeKey::new(code, depth, pc, dest, self.config.include_call_depth);
            add_hitcount(self.constructor_hits.entry(key).or_default(), 1);
        } else {
            self.store_hit(code, depth, pc, dest);
        }
    }

    /// Returns the hits of this execution, in no particular order, with each constructor's hits
    /// under its key.
    fn hits(&self) -> Vec<EdgeCovHit> {
        let include_depth = self.config.include_call_depth;
        let dense = self.dense_hitcount.iter().map(move |(edge, &count)| EdgeCovHit {
            edge: edge.key(&self.codes, include_depth),
            count,
        });
        let wide = self.wide_hitcount.iter().map(|(&edge, &count)| EdgeCovHit { edge, count });
        let runtime = dense.chain(wide);
        if self.constructor_hits.is_empty() {
            return runtime.collect();
        }
        let mut constructors = HashMap::<EdgeKey, u8>::default();
        for (&edge, &count) in &self.constructor_hits {
            add_hitcount(constructors.entry(self.constructor_key(edge)).or_default(), count);
        }
        let mut hits = Vec::with_capacity(self.edge_count());
        for hit in runtime {
            match constructors.get_mut(&hit.edge) {
                Some(count) => add_hitcount(count, hit.count),
                None => hits.push(hit),
            }
        }
        hits.extend(constructors.into_iter().map(|(edge, count)| EdgeCovHit { edge, count }));
        hits
    }

    /// Returns the constructor edge `edge`, recorded by initcode hash, under its constructor's key.
    fn constructor_key(&self, edge: EdgeKey) -> EdgeKey {
        match self.constructors.get(&edge.code_hash) {
            Some(&(_, _, code_hash)) => EdgeKey { code_hash, ..edge },
            None => edge,
        }
    }

    fn hash_edge_id(&mut self, code_hash: B256, depth: usize, pc: usize, jump_dest: U256) -> usize {
        let mut hash = FNV_OFFSET_BASIS;
        hash_bytes(&mut hash, code_hash.as_slice());
        if self.config.include_call_depth {
            hash_bytes(&mut hash, &depth.to_le_bytes());
        }
        hash_bytes(&mut hash, &pc.to_le_bytes());
        hash_bytes(&mut hash, &jump_dest.to_be_bytes::<32>());
        // The hash is used to index into the hitcount array,
        // so it must be modulo the map size.
        (hash % self.hitcount.len() as u64) as usize
    }

    #[cfg(test)]
    fn dense_hits(&self) -> Vec<EdgeCovHit> {
        let mut hits = self.hits();
        hits.sort_by_key(|hit| hit.edge);
        hits
    }

    /// Store comparison operands for CmpLog-style guided fuzzing.
    fn store_cmp(&mut self, cmp: CmpOperands) {
        let Some(cmp_log) = &mut self.cmp_log else {
            return;
        };

        let site = CmpSiteKey::new(&cmp);
        if let Some(count) = self.cmp_site_counts.get_mut(&site) {
            if *count >= MAX_CMP_OBSERVATIONS_PER_SITE {
                return;
            }
            *count += 1;
            cmp_log.push(cmp);
        } else if self.cmp_site_counts.len() < MAX_CMP_LOG_SITES {
            self.cmp_site_counts.insert(site, 1);
            cmp_log.push(cmp);
        }
    }

    /// Logs the last `SUB` as an equality comparison when a `JUMPI` at `address` branches on its
    /// nonzero result: solc compiles `if (a == b)` to `SUB` + `JUMPI`.
    fn store_sub_branch(&mut self, condition: U256, address: Address) {
        if let Some(sub) = self.last_sub.take()
            && sub.address == address
            && !condition.is_zero()
            && condition == sub.op1.wrapping_sub(sub.op2)
        {
            self.store_cmp(sub);
        }
    }

    fn do_step<T: EvmTypesHost>(&mut self, interp: &Interpreter<'_, '_, T>) {
        // The hash of the running code, cached by the bytecode: the deployed code of a call or
        // the initcode of a create.
        let code_hash = interp.original_bytecode_hash();
        let is_create = interp.message().kind.is_create();
        let constructor = is_create.then(|| {
            let code = interp.active_bytecode().original_byte_slice();
            *self.constructors.entry(code_hash).or_insert_with(|| {
                let key = solc_metadata_end(code).map_or(code_hash, |end| keccak256(&code[..end]));
                (code.len(), 0, key)
            })
        });
        let current_pc = interp.pc();
        let runtime = (!is_create).then(|| {
            if self.last_runtime.0 != code_hash {
                let code = interp.active_bytecode().original_byte_slice();
                self.last_runtime = (code_hash, runtime_key(&self.deployments, code_hash, code));
            }
            self.last_runtime.1
        });
        // The code a jump to `jump_dest` is keyed by: its runtime key if the jump and its
        // destination are in the code the runtime was copied from, else its hash.
        let edge_code = |jump_dest: U256| match runtime {
            Some((key, copied_len))
                if current_pc < copied_len && jump_dest < U256::from(copied_len) =>
            {
                key
            }
            _ => code_hash,
        };
        // Journal depth of the frame, which counts the top-level frame as 1.
        let depth = usize::from(interp.message().depth) + 1;
        let stack = interp.stack();

        match interp.opcode() {
            opcode::JUMP => {
                // unconditional jump
                if let Some(jump_dest) = stack.peek(0) {
                    self.store_jump(is_create, edge_code(jump_dest), depth, current_pc, jump_dest);
                }
            }
            opcode::JUMPI => {
                if let Some(stack_value) = stack.peek(1) {
                    let jump_dest = if stack_value.is_zero() {
                        // fall through
                        Some(U256::from(current_pc + 1))
                    } else {
                        // branch taken
                        stack.peek(0)
                    };

                    if let Some(jump_dest) = jump_dest {
                        let code = edge_code(jump_dest);
                        self.store_jump(is_create, code, depth, current_pc, jump_dest);
                    }
                }
            }
            // A constructor copying from its initcode below the offset it is keyed by: key it by
            // the initcode before the copy.
            opcode::CODECOPY => {
                if let Some((bound, ..)) = constructor
                    && let (Some(offset), Some(size)) = (stack.peek(1), stack.peek(2))
                    && !size.is_zero()
                    && let Ok(offset) = usize::try_from(offset)
                    && (1..bound).contains(&offset)
                {
                    let code = interp.active_bytecode().original_byte_slice();
                    let size = size.saturating_to();
                    self.constructors.insert(code_hash, (offset, size, keccak256(&code[..offset])));
                }
            }
            _ => {}
        }
    }

    fn do_cmp_step<T: EvmTypesHost>(&mut self, interp: &Interpreter<'_, '_, T>) {
        if self.cmp_log.is_none() {
            return;
        }

        let address = interp.message().destination;
        let current_pc = interp.pc();
        let stack = interp.stack();

        match interp.opcode() {
            op @ (opcode::EQ | opcode::LT | opcode::SLT | opcode::GT | opcode::SGT) => {
                if let (Some(op1), Some(op2)) = (stack.peek(0), stack.peek(1)) {
                    self.store_cmp(CmpOperands { op1, op2, pc: current_pc, address, opcode: op });
                }
            }
            op @ opcode::ISZERO => {
                if let Some(op1) = stack.peek(0) {
                    self.store_cmp(CmpOperands {
                        op1,
                        op2: U256::ZERO,
                        pc: current_pc,
                        address,
                        opcode: op,
                    });
                }
            }
            op @ opcode::SUB => {
                if let (Some(op1), Some(op2)) = (stack.peek(0), stack.peek(1)) {
                    self.last_sub =
                        Some(CmpOperands { op1, op2, pc: current_pc, address, opcode: op });
                }
            }
            opcode::JUMPI => {
                if let Some(condition) = stack.peek(1) {
                    self.store_sub_branch(condition, address);
                }
            }
            _ => {}
        }
    }
}

impl Default for EdgeCovInspector {
    fn default() -> Self {
        Self::new()
    }
}

impl From<EdgeCovInspector> for EdgeCoverage {
    fn from(mut inspector: EdgeCovInspector) -> Self {
        match inspector.config.kind {
            // Hits are deliberately not sorted here — this is the per-call drain
            // path and `merge_edge_coverage` doesn't care about order. Consumers
            // that need a deterministic order (e.g. `snapshot_edge_fingerprint`)
            // sort locally.
            EdgeCovKind::CollisionFree => Self::CollisionFree(inspector.hits()),
            EdgeCovKind::Hash => {
                for (edge, count) in mem::take(&mut inspector.constructor_hits) {
                    let edge = inspector.constructor_key(edge);
                    let depth = edge.depth.unwrap_or_default();
                    let id = inspector.hash_edge_id(edge.code_hash, depth, edge.pc, edge.jump_dest);
                    add_hitcount(&mut inspector.hitcount[id], count);
                }
                Self::Hash(inspector.hitcount)
            }
        }
    }
}

impl<T: EvmTypesHost> Inspector<T> for EdgeCovInspector {
    fn inspector_config(&self) -> InspectorConfig {
        let mut steps = OpcodeSet::EMPTY;
        if self.collect_edges {
            steps = steps.union(EDGE_OPCODES);
        }
        if self.cmp_log.is_some() {
            steps = steps.union(CMP_OPCODES);
        }
        InspectorConfig::new().with_steps(steps)
    }

    #[inline]
    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let op = interp.opcode();
        if self.collect_edges && EDGE_OPCODES.contains(op) {
            self.do_step(interp);
        }
        if self.cmp_log.is_some() && CMP_OPCODES.contains(op) {
            self.do_cmp_step(interp);
        }
    }

    /// Records the code a constructor patched immutables into, see [`EdgeKey`].
    fn create_end(
        &mut self,
        _interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        if !self.collect_edges || !result.is_success() {
            return;
        }
        let deployed = &result.output[..];
        if let Some(&(offset, size, _)) = self.constructors.get(&message.code.hash_slow())
            && let Some(copied) =
                message.code.original_byte_slice().get(offset..offset + size.min(deployed.len()))
            && let Some(immutables) = immutables(copied, deployed)
        {
            let mut deployments = self.deployments.write().unwrap_or_else(PoisonError::into_inner);
            deployments.insert(copied, immutables, deployed.len());
            self.last_runtime = Default::default();
        }
    }
}

/// The instructions at which the inspector records an edge, or re-keys a constructor.
const EDGE_OPCODES: OpcodeSet = opcodes([opcode::JUMP, opcode::JUMPI, opcode::CODECOPY]);

/// The instructions at which the inspector records comparison operands.
const CMP_OPCODES: OpcodeSet = opcodes([
    opcode::EQ,
    opcode::LT,
    opcode::GT,
    opcode::SLT,
    opcode::SGT,
    opcode::ISZERO,
    opcode::SUB,
    opcode::JUMPI,
]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CmpSiteKey {
    address: Address,
    pc: usize,
    opcode: u8,
}

impl Hash for CmpSiteKey {
    /// Hashes a 16-byte digest of the site, for the same reason as [`EdgeKey`].
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let address = u64::from_be_bytes(self.address.0[12..].try_into().unwrap());
        state.write_u64(address);
        state.write_u64(self.pc as u64 ^ u64::from(self.opcode).rotate_left(56));
    }
}

impl CmpSiteKey {
    const fn new(cmp: &CmpOperands) -> Self {
        Self { address: cmp.address, pc: cmp.pc, opcode: cmp.opcode }
    }
}

/// Number of copied codes at which [`Deployments`] stops recording more.
const MAX_COPIED_CODES: usize = 1 << 12;

/// Number of runtime keys at which [`Deployments`] forgets them.
const MAX_RUNTIME_KEYS: usize = 1 << 16;

/// The key of runtime code, and the length of the code it was copied from, below which its
/// jumps and their destinations must be to take that key, see [`Deployments::key`].
type RuntimeKey = (B256, usize);

/// The code that deployments wrote immutables into, see [`EdgeKey`].
#[derive(Debug, Default)]
struct Deployments {
    /// By the length of the deployed code, the hash and length of each code that a deployment
    /// copied, and the starts of the `PUSH32` operands it patched in it.
    copied: HashMap<usize, Vec<(B256, usize, Vec<usize>)>>,
    /// Number of entries in `copied`.
    copied_count: usize,
    /// Key of each runtime code looked up, by its hash.
    keys: B256HashMap<RuntimeKey>,
}

impl Deployments {
    /// Records that a deployment of `len` bytes patched the `PUSH32` operands at `immutables` in
    /// `copied`, and appended the rest.
    fn insert(&mut self, copied: &[u8], immutables: Vec<usize>, len: usize) {
        let entry = (keccak256(copied), copied.len(), immutables);
        let entries = self.copied.entry(len).or_default();
        if self.copied_count < MAX_COPIED_CODES && !entries.contains(&entry) {
            entries.push(entry);
            self.copied_count += 1;
            // Code looked up before may differ from this one only in these immutables.
            self.keys.clear();
        }
    }

    /// Returns the key of runtime code `code` with hash `code_hash`: if it differs from code that
    /// a deployment copied only in the immutables the deployment wrote, the hash of the copied
    /// code and its length, else its own hash. Jumps in or into the bytes after the copied code
    /// keep the code's own hash, so code that differs there never shares their edges. Of several
    /// such copied codes, the longest is the key.
    fn key(&self, code_hash: B256, code: &[u8]) -> RuntimeKey {
        self.copied
            .get(&code.len())
            .into_iter()
            .flatten()
            .filter(|(key, copied_len, immutables)| {
                let mut prefix = code[..*copied_len].to_vec();
                for &start in immutables {
                    prefix[start..start + 32].fill(0);
                }
                keccak256(&prefix) == *key
            })
            .max_by_key(|(key, copied_len, _)| (*copied_len, *key))
            .map_or((code_hash, 0), |&(key, copied_len, _)| (key, copied_len))
    }

    /// Caches `key` as the key of the runtime code with hash `code_hash`.
    fn insert_key(&mut self, code_hash: B256, key: RuntimeKey) {
        if self.keys.len() >= MAX_RUNTIME_KEYS {
            self.keys.clear();
        }
        self.keys.insert(code_hash, key);
    }
}

/// Returns the key of runtime code `code` with hash `code_hash`, see [`Deployments::key`].
fn runtime_key(deployments: &RwLock<Deployments>, code_hash: B256, code: &[u8]) -> RuntimeKey {
    let (key, copied_count) = {
        let deployments = deployments.read().unwrap_or_else(PoisonError::into_inner);
        if deployments.copied.is_empty() {
            return (code_hash, 0);
        }
        if let Some(&key) = deployments.keys.get(&code_hash) {
            return key;
        }
        (deployments.key(code_hash, code), deployments.copied_count)
    };
    let mut deployments = deployments.write().unwrap_or_else(PoisonError::into_inner);
    // A deployment recorded meanwhile may change the key.
    let key = if deployments.copied_count == copied_count {
        key
    } else {
        deployments.key(code_hash, code)
    };
    deployments.insert_key(code_hash, key);
    key
}

/// Returns the start of each `PUSH32` operand that is zero in `copied` and that `deployed`
/// changes, if `deployed` is `copied` with immutables written in: with such operands changed, as
/// solc writes them, or with data appended, as Vyper does.
fn immutables(copied: &[u8], deployed: &[u8]) -> Option<Vec<usize>> {
    let (deployed, appended) = deployed.split_at(copied.len());
    let mut immutables = Vec::new();
    // The end of the last immutable, before which `deployed` is checked.
    let mut checked = 0;
    let mut pc = 0;
    while let Some(&op) = copied.get(pc) {
        let next = if (opcode::PUSH1..=opcode::PUSH32).contains(&op) {
            pc + usize::from(op - opcode::PUSH1) + 2
        } else {
            pc + 1
        };
        if op == opcode::PUSH32
            && let Some(operand) = copied.get(pc + 1..next)
            && operand == [0; 32]
            && deployed[pc + 1..next] != *operand
        {
            if copied[checked..pc + 1] != deployed[checked..pc + 1] {
                return None;
            }
            immutables.push(pc + 1);
            checked = next;
        }
        pc = next;
    }
    let appended = !copied.is_empty() && !appended.is_empty();
    ((appended || !immutables.is_empty()) && copied[checked..] == deployed[checked..])
        .then_some(immutables)
}

/// The `solc` key and the header of its 3-byte version value, which end solc's CBOR metadata.
const SOLC_VERSION_KEY: [u8; 6] = [0x64, b's', b'o', b'l', b'c', 0x43];

/// Returns the end of the last solc CBOR metadata in `initcode`, which precedes the constructor
/// arguments: a map that ends with the `solc` version, followed by its length as two big-endian
/// bytes.
fn solc_metadata_end(initcode: &[u8]) -> Option<usize> {
    initcode
        .windows(SOLC_VERSION_KEY.len())
        .rposition(|window| window == SOLC_VERSION_KEY)
        .and_then(|key| {
            let end = key + SOLC_VERSION_KEY.len() + 5;
            let &[high, low] = initcode.get(end - 2..end)? else { return None };
            let start = (end - 2).checked_sub(usize::from(u16::from_be_bytes([high, low])))?;
            (start < key && (0xa1..=0xb7).contains(&initcode[start])).then_some(end)
        })
}

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

/// Adds `hits` to the hitcount `count`, as counting each hit with `wrapping_add(1).max(1)` would:
/// a nonzero hitcount is the number of hits modulo 255, in `1..=255`.
fn add_hitcount(count: &mut u8, hits: u8) {
    *count = match (*count, hits) {
        (0, hits) | (hits, 0) => hits,
        (count, hits) => ((u16::from(count) + u16::from(hits) - 1) % 255 + 1) as u8,
    };
}

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspector::tests::{BRANCH, TARGET, inspect};
    use foundry_evm_core::evm::{EthEvmNetwork, FoundryEvmNetwork, TransactionRequestFor};

    fn dense_counts(inspector: &EdgeCovInspector) -> Vec<u8> {
        inspector.dense_hits().into_iter().map(|hit| hit.count).collect()
    }

    #[test]
    fn cmp_operands_defaults_and_clones() {
        let cmp = CmpOperands {
            op1: U256::from(123),
            op2: U256::from(456),
            pc: 42,
            address: Address::repeat_byte(0xaa),
            opcode: opcode::EQ,
        };

        assert_eq!(cmp.op1, U256::from(123));
        assert_eq!(cmp.op2, U256::from(456));
        assert_eq!(cmp.pc, 42);

        assert_eq!(CmpOperands::default(), CmpOperands::default());
        let cloned = cmp;
        assert_eq!(cloned, cmp);
    }

    #[test]
    fn cmp_log_starts_empty_and_is_returned_by_into_parts() {
        let inspector = EdgeCovInspector::new();

        assert!(inspector.get_cmp_log().is_empty());

        let (coverage, cmp_log) = inspector.into_parts();
        assert_eq!(coverage, EdgeCoverage::CollisionFree(Vec::new()));
        assert!(cmp_log.is_empty());
    }

    #[test]
    fn cmp_log_only_does_not_collect_edges() {
        let mut inspector = EdgeCovInspector::with_cmp_log_only();
        let addr = Address::ZERO;

        inspector.store_hit(B256::ZERO, 0, 0, U256::ONE);
        inspector.store_cmp(CmpOperands {
            op1: U256::from(123),
            op2: U256::from(456),
            pc: 42,
            address: addr,
            opcode: opcode::EQ,
        });

        let (coverage, cmp_log) = inspector.into_parts();
        assert_eq!(coverage, EdgeCoverage::CollisionFree(Vec::new()));
        assert_eq!(cmp_log.len(), 1);
    }

    #[test]
    fn collision_free_ids() {
        let mut inspector = EdgeCovInspector::new();
        let code = B256::ZERO;

        inspector.store_hit(code, 0, 0, U256::from(10));
        inspector.store_hit(code, 0, 0, U256::from(20));
        inspector.store_hit(code, 0, 1, U256::from(10));

        assert_eq!(inspector.edge_count(), 3);
        assert_eq!(dense_counts(&inspector), [1, 1, 1]);
    }

    #[test]
    fn same_edge_increments_same_dense_slot() {
        let mut inspector = EdgeCovInspector::new();
        let code = B256::ZERO;

        for _ in 0..5 {
            inspector.store_hit(code, 0, 42, U256::from(100));
        }

        assert_eq!(inspector.edge_count(), 1);
        assert_eq!(dense_counts(&inspector), [5]);
    }

    #[test]
    fn edge_index_map_keeps_indices_stable() {
        let code = B256::ZERO;
        let mut indices = EdgeIndexMap::default();
        let first = EdgeKey::new(code, 0, 0, U256::from(10), false);
        let second = EdgeKey::new(code, 0, 0, U256::from(20), false);

        assert_eq!(indices.edge_index(first), 0);
        assert_eq!(indices.edge_index(second), 1);
        assert_eq!(indices.edge_index(first), 0);
        assert_eq!(indices.edge_count(), 2);
    }

    #[test]
    fn hitcount_neverzero_on_wrap() {
        let mut inspector = EdgeCovInspector::new();
        let code = B256::ZERO;

        for _ in 0..256 {
            inspector.store_hit(code, 0, 0, U256::ONE);
        }

        assert_eq!(inspector.edge_count(), 1);
        assert_eq!(dense_counts(&inspector), [1]);
    }

    #[test]
    fn reset_clears_dense_hitcounts() {
        let mut inspector = EdgeCovInspector::new();
        let code = B256::ZERO;

        inspector.store_hit(code, 0, 0, U256::ONE);
        inspector.store_hit(code, 0, 0, U256::from(2));
        assert_eq!(inspector.edge_count(), 2);
        assert_eq!(dense_counts(&inspector), [1, 1]);

        inspector.reset();
        assert_eq!(inspector.edge_count(), 0);
        assert!(inspector.dense_hits().is_empty());

        inspector.store_hit(code, 0, 0, U256::ONE);
        assert_eq!(inspector.edge_count(), 1);
        assert_eq!(dense_counts(&inspector), [1]);
    }

    #[test]
    fn hash_ids_use_stable_encoding() {
        let mut inspector = EdgeCovInspector::with_config(EdgeCovConfig::legacy_hash_ids());
        let code = B256::ZERO;
        let pc = 42;
        let jump_dest = U256::from(100);

        inspector.store_hit(code, 0, pc, jump_dest);

        assert_eq!(inspector.hitcount[14275], 1);
        assert_eq!(inspector.hitcount.iter().filter(|&&count| count != 0).count(), 1);
    }

    #[test]
    fn call_depth_option_delineates_same_edge() {
        let code = B256::ZERO;

        let mut without_depth = EdgeCovInspector::new();
        without_depth.store_hit(code, 0, 0, U256::ONE);
        without_depth.store_hit(code, 1, 0, U256::ONE);
        assert_eq!(without_depth.edge_count(), 1);
        assert_eq!(dense_counts(&without_depth), [2]);

        let mut with_depth =
            EdgeCovInspector::with_config(EdgeCovConfig::new(EdgeCovKind::CollisionFree, true));
        with_depth.store_hit(code, 0, 0, U256::ONE);
        with_depth.store_hit(code, 1, 0, U256::ONE);
        assert_eq!(with_depth.edge_count(), 2);
        assert_eq!(dense_counts(&with_depth), [1, 1]);
    }

    #[test]
    fn edges_keep_their_codes_across_many_contracts() {
        // More contracts than a packed edge can index, visited in turn twice, as a multicall does.
        let codes =
            (0..5000u32).map(|i| B256::left_padding_from(&i.to_be_bytes())).collect::<Vec<_>>();
        let config = EdgeCovConfig::new(EdgeCovKind::CollisionFree, false);
        let mut inspector = EdgeCovInspector::with_config(config);
        for _ in 0..2 {
            for &code in &codes {
                inspector.store_hit(code, 1, 7, U256::from(42));
            }
        }

        let expected = codes
            .iter()
            .map(|&code| EdgeCovHit {
                edge: EdgeKey::new(code, 1, 7, U256::from(42), false),
                count: 2,
            })
            .collect::<Vec<_>>();
        assert_eq!(inspector.dense_hits(), expected);
        assert_eq!(inspector.codes.len(), codes.len());
    }

    #[test]
    fn edges_report_their_keys_whether_packed_or_not() {
        let first = B256::repeat_byte(0x11);
        let second = B256::repeat_byte(0x22);
        // The last three do not fit a packed edge: their jump destination, pc and depth are out
        // of its range.
        let edges = [
            (first, 1, 7, U256::from(42)),
            (second, 2, 7, U256::from(42)),
            (first, 3, (1 << 20) - 1, U256::from((1 << 20) - 1)),
            (second, 1, 7, U256::MAX),
            (first, 1, 1 << 20, U256::ONE),
            (second, 1 << 12, 7, U256::ONE),
        ];
        for include_depth in [false, true] {
            let config = EdgeCovConfig::new(EdgeCovKind::CollisionFree, include_depth);
            let mut inspector = EdgeCovInspector::with_config(config);
            let mut expected = Vec::new();
            for (code, depth, pc, jump_dest) in edges {
                inspector.store_hit(code, depth, pc, jump_dest);
                inspector.store_hit(code, depth, pc, jump_dest);
                let edge = EdgeKey::new(code, depth, pc, jump_dest, include_depth);
                expected.push(EdgeCovHit { edge, count: 2 });
            }
            expected.sort_by_key(|hit| hit.edge);
            // The depth only takes part in the key when it is part of the edge identity.
            assert_eq!(inspector.wide_hitcount.len(), if include_depth { 3 } else { 2 });
            assert_eq!(inspector.dense_hits(), expected);
        }
    }

    #[test]
    fn reset_clears_hitcount_and_cmp_log() {
        let mut inspector = EdgeCovInspector::with_cmp_log();

        inspector.store_hit(B256::ZERO, 0, 0, U256::ONE);
        inspector.store_cmp(CmpOperands {
            op1: U256::from(123),
            op2: U256::from(456),
            pc: 42,
            address: Address::ZERO,
            opcode: opcode::EQ,
        });

        inspector.reset();

        assert!(inspector.dense_hits().is_empty());
        assert!(inspector.get_cmp_log().is_empty());
    }

    #[test]
    fn cmp_log_is_capped_per_site() {
        let mut inspector = EdgeCovInspector::with_cmp_log();

        for i in 0..usize::from(MAX_CMP_OBSERVATIONS_PER_SITE) + 1 {
            inspector.store_cmp(CmpOperands {
                op1: U256::from(i),
                op2: U256::from(i + 1),
                pc: 42,
                address: Address::ZERO,
                opcode: opcode::EQ,
            });
        }

        assert_eq!(inspector.get_cmp_log().len(), usize::from(MAX_CMP_OBSERVATIONS_PER_SITE));
    }

    #[test]
    fn cmp_log_caps_sites_without_starving_later_observations() {
        let mut inspector = EdgeCovInspector::with_cmp_log();

        for i in 0..usize::from(MAX_CMP_OBSERVATIONS_PER_SITE) * 2 {
            inspector.store_cmp(CmpOperands {
                op1: U256::from(i),
                op2: U256::from(i + 1),
                pc: 1,
                address: Address::ZERO,
                opcode: opcode::EQ,
            });
        }
        inspector.store_cmp(CmpOperands {
            op1: U256::from(123),
            op2: U256::from(456),
            pc: 2,
            address: Address::ZERO,
            opcode: opcode::EQ,
        });

        assert_eq!(inspector.get_cmp_log().len(), usize::from(MAX_CMP_OBSERVATIONS_PER_SITE) + 1);
        assert_eq!(inspector.get_cmp_log().last().unwrap().pc, 2);
    }

    #[test]
    fn constructor_hits_take_their_final_keys() {
        let (a, b, c) = (B256::repeat_byte(1), B256::repeat_byte(2), B256::repeat_byte(3));
        let (key_ab, key_c) = (B256::repeat_byte(4), B256::repeat_byte(5));
        for order in [[a, b, c], [c, b, a]] {
            let mut inspector = EdgeCovInspector::new();
            for code in order {
                inspector.store_jump(true, code, 1, 4, U256::from(6));
            }
            // Runtime code whose hash is a constructor's key, as when its bytes are another
            // constructor's initcode before its arguments.
            inspector.store_jump(false, key_ab, 1, 4, U256::from(6));
            // Runtime code that a constructor also ran as initcode keeps its own edge.
            inspector.store_jump(false, c, 1, 4, U256::from(6));
            // Does not fit a packed edge.
            inspector.store_jump(true, b, 1, 1 << 20, U256::ONE);
            // `c` first copied from where `a` and `b` did, then from lower.
            inspector.constructors.insert(a, (48, 0, key_ab));
            inspector.constructors.insert(b, (48, 0, key_ab));
            inspector.constructors.insert(c, (32, 0, key_c));

            let hit = |code, pc, jump_dest, count| EdgeCovHit {
                edge: EdgeKey::new(code, 1, pc, jump_dest, false),
                count,
            };
            assert_eq!(
                inspector.dense_hits(),
                [
                    hit(c, 4, U256::from(6), 1),
                    hit(key_ab, 4, U256::from(6), 3),
                    hit(key_ab, 1 << 20, U256::ONE, 1),
                    hit(key_c, 4, U256::from(6), 1),
                ]
            );
        }
    }

    #[test]
    fn hitcounts_add_as_single_hits() {
        for (counts, total) in
            [(&[200u8, 100][..], 300u32), (&[100, 156, 1], 257), (&[255, 255], 510)]
        {
            let mut merged = 0;
            for &count in counts {
                add_hitcount(&mut merged, count);
            }
            let mut single = 0u8;
            for _ in 0..total {
                single = single.wrapping_add(1).max(1);
            }
            assert_eq!(merged, single, "{counts:?}");
        }
    }

    /// A 22-byte constructor that jumps from pc 4 to 6, then copies its 32-byte argument from the
    /// end of its initcode in two halves, first the one at offset 22, as Vyper copies arguments.
    const CONSTRUCTOR: [u8; 22] = [
        0x60, 0x01, 0x60, 0x06, 0x57, 0x00, 0x5b, // PUSH1 1 PUSH1 6 JUMPI STOP JUMPDEST
        0x60, 0x10, 0x60, 0x16, 0x60, 0x00, 0x39, // CODECOPY(0, 22, 16)
        0x60, 0x10, 0x60, 0x26, 0x60, 0x00, 0x39, // CODECOPY(0, 38, 16)
        0x00, // STOP
    ];

    /// Deploys [`CONSTRUCTOR`] with the 32-byte input as its argument.
    const FACTORY: &[u8] = &[
        0x75, 0x60, 0x01, 0x60, 0x06, 0x57, 0x00, 0x5b, 0x60, 0x10, 0x60, 0x16, 0x60, 0x00, 0x39,
        0x60, 0x10, 0x60, 0x26, 0x60, 0x00, 0x39, 0x00, // PUSH22 constructor
        0x60, 0x00, 0x52, // MSTORE at 0, so the constructor is at 10..32
        0x60, 0x20, 0x60, 0x00, 0x60, 0x20, 0x37, // CALLDATACOPY the input to 32..64
        0x60, 0x36, 0x60, 0x0a, 0x60, 0x00, 0xf0, // CREATE from 10..64
        0x00, // STOP
    ];

    fn edge_coverage_suite<FEN: FoundryEvmNetwork>()
    where
        TransactionRequestFor<FEN>: Default,
    {
        for (input, jump_dest) in [(1u64, 10u64), (2, 9)] {
            let inspector =
                EdgeCovInspector::with_config(EdgeCovConfig::new(EdgeCovKind::CollisionFree, true));
            let mut inspector_with_cmp = inspector.clone();
            inspector_with_cmp.enable_cmp_log(true);
            let inspector_elsewhere = inspector.clone();
            let (status, inspector) =
                inspect::<FEN, _>(TARGET, BRANCH, U256::from(input), inspector);
            assert!(status);
            // The top-level frame has depth 1.
            let edge = EdgeKey {
                code_hash: keccak256(BRANCH),
                depth: Some(1),
                pc: 8,
                jump_dest: U256::from(jump_dest),
            };
            assert_eq!(inspector.dense_hits(), [EdgeCovHit { edge, count: 1 }]);

            // The same code deployed at another address, as a redeployed contract or a proxy's
            // implementation, takes the same edges rather than new ones.
            let elsewhere = Address::with_last_byte(0xC1);
            let (_, inspector_elsewhere) =
                inspect::<FEN, _>(elsewhere, BRANCH, U256::from(input), inspector_elsewhere);
            assert_eq!(inspector_elsewhere.dense_hits(), inspector.dense_hits());

            // A factory that deploys with the input as the constructor argument takes the same
            // constructor edge whatever the argument, keyed by the initcode before it. The inputs
            // differ in both halves of the argument.
            let (status, inspector_factory) = inspect::<FEN, _>(
                TARGET,
                FACTORY,
                U256::from(input) << 128 | U256::from(input),
                EdgeCovInspector::with_config(EdgeCovConfig::new(EdgeCovKind::CollisionFree, true)),
            );
            assert!(status);
            let edge = EdgeKey {
                code_hash: keccak256(CONSTRUCTOR),
                depth: Some(2),
                pc: 4,
                jump_dest: U256::from(6),
            };
            assert_eq!(inspector_factory.dense_hits(), [EdgeCovHit { edge, count: 1 }]);

            // Legacy hash IDs, which are hashed after the constructor is re-keyed.
            let legacy = EdgeCovInspector::with_config(EdgeCovConfig::legacy_hash_ids());
            let slot = legacy.clone().hash_edge_id(keccak256(CONSTRUCTOR), 2, 4, U256::from(6));
            let (_, legacy) = inspect::<FEN, _>(
                TARGET,
                FACTORY,
                U256::from(input) << 128 | U256::from(input),
                legacy,
            );
            let EdgeCoverage::Hash(hitcount) = legacy.into() else { unreachable!() };
            let hit = hitcount.iter().enumerate().filter(|(_, count)| **count != 0);
            assert_eq!(hit.collect::<Vec<_>>(), [(slot, &1)]);

            let (_, inspector) =
                inspect::<FEN, _>(TARGET, BRANCH, U256::from(input), inspector_with_cmp);
            assert_eq!(
                inspector.get_cmp_log(),
                [CmpOperands {
                    op1: U256::ONE,
                    op2: U256::from(input),
                    pc: 5,
                    address: TARGET,
                    opcode: opcode::EQ,
                }]
            );
        }
    }

    #[test]
    fn edge_coverage() {
        edge_coverage_suite::<foundry_evm_core::evm::EthEvmNetwork>();
        edge_coverage_suite::<foundry_evm_core::evm::TempoEvmNetwork>();
        #[cfg(feature = "optimism")]
        edge_coverage_suite::<foundry_evm_core::evm::OpEvmNetwork>();
        #[cfg(feature = "base")]
        edge_coverage_suite::<foundry_evm_core::evm::BaseEvmNetwork>();
        #[cfg(feature = "monad")]
        edge_coverage_suite::<foundry_evm_core::evm::MonadEvmNetwork>();
    }

    #[test]
    fn sub_is_logged_only_when_next_jumpi_branches_on_its_nonzero_result() {
        let mut inspector = EdgeCovInspector::with_cmp_log();
        let address = Address::repeat_byte(0xaa);
        let sub = CmpOperands {
            op1: U256::from(7),
            op2: U256::from(42),
            pc: 3,
            address,
            opcode: opcode::SUB,
        };
        let result = sub.op1.wrapping_sub(sub.op2);

        inspector.last_sub = Some(sub);
        inspector.store_sub_branch(result, Address::ZERO);
        inspector.last_sub = Some(CmpOperands { op2: sub.op1, ..sub });
        inspector.store_sub_branch(U256::ZERO, address);
        assert!(inspector.get_cmp_log().is_empty());

        inspector.last_sub = Some(sub);
        inspector.store_sub_branch(result, address);
        inspector.store_sub_branch(result, address);
        assert_eq!(inspector.get_cmp_log(), [sub]);
    }

    const fn solc_metadata(version: u8) -> [u8; 12] {
        [0xa1, 0x64, b's', b'o', b'l', b'c', 0x43, 0, 8, version, 0, 10]
    }

    #[test]
    fn constructor_reverting_before_copying_is_keyed_without_its_arguments() {
        // Jumps from pc 4 to 6, then reverts.
        const CONSTRUCTOR: [u8; 11] =
            [0x60, 0x01, 0x60, 0x06, 0x57, 0x00, 0x5b, 0x60, 0x00, 0x80, 0xfd];
        // Deploys `CONSTRUCTOR` and its solc metadata at 9..32 with the input as its argument.
        let factory = [
            &[0x76][..],
            &CONSTRUCTOR,
            &solc_metadata(24),
            &[0x60, 0x00, 0x52],                         // MSTORE at 0.
            &[0x60, 0x20, 0x60, 0x00, 0x60, 0x20, 0x37], // CALLDATACOPY the input to 32..64.
            &[0x60, 0x37, 0x60, 0x09, 0x60, 0x00, 0xf0], // CREATE from 9..64.
            &[0x00],
        ]
        .concat();
        let config = EdgeCovConfig::new(EdgeCovKind::CollisionFree, true);
        let code_hash = keccak256([&CONSTRUCTOR[..], &solc_metadata(24)].concat());
        let edge = EdgeKey::new(code_hash, 2, 4, U256::from(6), true);
        for input in [1, 2] {
            let inspector = EdgeCovInspector::with_config(config);
            let (status, inspector) =
                inspect::<EthEvmNetwork, _>(TARGET, &factory, U256::from(input), inspector);
            assert!(status);
            assert_eq!(inspector.dense_hits(), [EdgeCovHit { edge, count: 1 }]);
        }
    }

    #[test]
    fn runtime_code_is_keyed_without_its_immutables() {
        // `PUSH32` of an immutable at 1..33, then a jump from pc 38 to 40.
        const RUNTIME: [u8; 42] = {
            let mut runtime = [0; 42];
            runtime[0] = 0x7f;
            let tail = [0x50, 0x60, 0x01, 0x60, 0x28, 0x57, 0x00, 0x5b, 0x00];
            let mut i = 0;
            while i < tail.len() {
                runtime[33 + i] = tail[i];
                i += 1;
            }
            runtime
        };
        // Copies the runtime code at 19..61 to memory, writes its argument at 61..93 into the
        // immutable as solc does, and returns it.
        const PATCHING: [u8; 19] = [
            0x60, 0x2a, 0x60, 0x13, 0x60, 0x00, 0x39, // CODECOPY 19..61 to 0.
            0x60, 0x20, 0x60, 0x3d, 0x60, 0x01, 0x39, // CODECOPY 61..93 to 1.
            0x60, 0x2a, 0x60, 0x00, 0xf3, // RETURN 0..42.
        ];
        // Copies the runtime code at 19..61 to memory, appends its argument at 61..93 to it as
        // Vyper does, and returns both.
        const APPENDING: [u8; 19] = [
            0x60, 0x2a, 0x60, 0x13, 0x60, 0x00, 0x39, // CODECOPY 19..61 to 0.
            0x60, 0x20, 0x60, 0x3d, 0x60, 0x2a, 0x39, // CODECOPY 61..93 to 42.
            0x60, 0x4a, 0x60, 0x00, 0xf3, // RETURN 0..74.
        ];
        // Deploys the constructor and runtime code at 34..95 with the input as its argument,
        // then calls the deployed contract.
        let factory = |constructor: &[u8], runtime: &[u8]| {
            [
                &[0x60, 0x3d, 0x60, 0x22, 0x60, 0x00, 0x39][..], // CODECOPY 34..95 to 0.
                &[0x60, 0x00, 0x35, 0x60, 0x3d, 0x52],           // MSTORE the input at 61.
                &[0x60, 0x5d, 0x60, 0x00, 0x60, 0x00, 0xf0],     // CREATE from 0..93.
                &[0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x85, 0x5a, 0xf1],
                &[0x00],
                constructor,
                runtime,
            ]
            .concat()
        };
        let template =
            EdgeCovInspector::with_config(EdgeCovConfig::new(EdgeCovKind::CollisionFree, true));
        let hits = |code: &[u8], input| {
            let (status, inspector) =
                inspect::<EthEvmNetwork, _>(TARGET, code, U256::from(input), template.clone());
            assert!(status);
            inspector.dense_hits()
        };
        let hit = |runtime: &[u8], depth| {
            let edge = EdgeKey::new(keccak256(runtime), depth, 38, U256::from(40), true);
            [EdgeCovHit { edge, count: 1 }]
        };

        let mut other = RUNTIME;
        other[39] = 0xfe;
        let immutable = U256::from(2).to_be_bytes::<32>();
        for (constructor, deployed) in [
            (PATCHING, [&RUNTIME[..1], &immutable, &RUNTIME[33..]].concat()),
            (APPENDING, [&RUNTIME[..], &immutable].concat()),
        ] {
            assert_eq!(hits(&factory(&constructor, &RUNTIME), 1), hit(&RUNTIME, 2));
            assert_eq!(hits(&factory(&constructor, &RUNTIME), 2), hit(&RUNTIME, 2));
            // Other runtime code deployed by the same constructor keeps its own key.
            assert_eq!(hits(&factory(&constructor, &other), 1), hit(&other, 2));
            // A later call, through another clone of the inspector, keys the deployed code the
            // same.
            assert_eq!(hits(&deployed, 0), hit(&RUNTIME, 1));
        }
        // Appended data takes the key of the copied code even when it holds a `JUMPDEST`.
        assert_eq!(hits(&factory(&APPENDING, &RUNTIME), 0x5b), hit(&RUNTIME, 2));
        // A jump in appended code, which the copied code falls through into, keeps the deployed
        // code's own hash.
        let mut falls_through = RUNTIME;
        falls_through[41] = 0x5b;
        // `PUSH1 1; PUSH1 49; JUMPI` at 42..47, jumping to a `JUMPDEST` at 49.
        let mut tail = [0; 32];
        tail[..9].copy_from_slice(&[0x60, 0x01, 0x60, 0x31, 0x57, 0x00, 0x00, 0x5b, 0x00]);
        let (status, inspector) = inspect::<EthEvmNetwork, _>(
            TARGET,
            &factory(&APPENDING, &falls_through),
            U256::from_be_bytes(tail),
            template.clone(),
        );
        assert!(status);
        let deployed = [&falls_through[..], &tail].concat();
        let edge = EdgeKey::new(keccak256(&deployed), 2, 46, U256::from(49), true);
        let mut expected = vec![hit(&falls_through, 2)[0], EdgeCovHit { edge, count: 1 }];
        expected.sort_by_key(|hit| hit.edge);
        assert_eq!(inspector.dense_hits(), expected);
        // So does a jump from the copied code into appended code, here to a `JUMPDEST` at 43.
        let mut into_tail = RUNTIME;
        into_tail[37] = 0x2b;
        let mut tail = [0; 32];
        tail[1] = 0x5b;
        let (status, inspector) = inspect::<EthEvmNetwork, _>(
            TARGET,
            &factory(&APPENDING, &into_tail),
            U256::from_be_bytes(tail),
            template.clone(),
        );
        assert!(status);
        let deployed = [&into_tail[..], &tail].concat();
        let edge = EdgeKey::new(keccak256(&deployed), 2, 38, U256::from(43), true);
        assert_eq!(inspector.dense_hits(), [EdgeCovHit { edge, count: 1 }]);
    }
}
