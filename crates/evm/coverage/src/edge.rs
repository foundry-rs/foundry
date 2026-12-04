use alloy_primitives::{
    Address, B256, U256, keccak256,
    map::{B256HashMap, Entry, HashMap},
};
use core::{
    fmt,
    hash::{Hash, Hasher},
    mem,
    ops::Range,
};
use evm2::{
    EvmTypesHost, Inspector, InspectorConfig, OpcodeSet,
    interpreter::{Interpreter, op as opcode},
};
use foundry_evm_core::{
    edgecov::{InstrumentedEdgeHit, MAX_CMP_LOG_SITES, MAX_CMP_OBSERVATIONS_PER_SITE},
    utils::opcodes,
};
use std::sync::{LazyLock, PoisonError, RwLock};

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
/// another instance of a contract does not count as new coverage. Runtime code that differs
/// between deployments, such as code with different immutables, still has its own edges. Code is
/// hashed with the solc CBOR metadata in it zeroed, both its own and that of the contracts it
/// embeds to deploy them, so an edit that only changes metadata, such as to a comment, keeps its
/// edges. Bytes that can execute, such as a pushed constant that looks like metadata, are not
/// zeroed; only a jump into the metadata, which solc never emits, is not counted as executing it.
/// Vyper's metadata is hashed as code.
///
/// A constructor is keyed by the hash of its initcode before the lowest offset it copies from it.
/// Solidity and Vyper constructors copy their arguments and runtime code, which follow their own
/// code, so deploying a contract with other arguments takes the same edges, while constructors
/// with different code keep their own. Until a constructor copies from its initcode, such as when
/// it reverts first, it is keyed by the hash of its initcode up to the end of the last solc
/// metadata in it, which precedes the arguments, or by the hash of its whole initcode if it has
/// none. One that reverts before copying its runtime code keeps the key of the lowest offset that
/// it, or another run of the same initcode in this execution, copied from.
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
    /// By the hash of its initcode, the offset below which each constructor of this execution
    /// is keyed, and its key: the hash of the initcode before that offset. The offset is the
    /// lowest one the constructor copied from, else the end of the last solc metadata in it, else
    /// the initcode length.
    constructors: B256HashMap<(usize, B256)>,
    /// The latest runtime code hash and its key, see [`runtime_key`].
    last_runtime: (B256, B256),
    /// Hitcounts of constructor edges by initcode hash, kept apart from those of runtime code and
    /// keyed when the coverage is taken because a constructor's key can change until then.
    constructor_hits: HashMap<EdgeKey, u8>,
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
            last_runtime: (B256::ZERO, B256::ZERO),
            constructor_hits: HashMap::default(),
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
            Some(&(_, code_hash)) => EdgeKey { code_hash, ..edge },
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
        // the initcode of a create. A call's is replaced by its key.
        let mut code_hash = interp.original_bytecode_hash();
        let is_create = interp.message().kind.is_create();
        let code = interp.active_bytecode().original_byte_slice();
        let constructor = if is_create {
            let initial = || initial_constructor(code_hash, code);
            Some(*self.constructors.entry(code_hash).or_insert_with(initial))
        } else {
            if self.last_runtime.0 != code_hash {
                self.last_runtime = (code_hash, runtime_key(code_hash, code));
            }
            code_hash = self.last_runtime.1;
            None
        };
        // Journal depth of the frame, which counts the top-level frame as 1.
        let depth = usize::from(interp.message().depth) + 1;
        let current_pc = interp.pc();
        let stack = interp.stack();

        match interp.opcode() {
            opcode::JUMP => {
                // unconditional jump
                if let Some(jump_dest) = stack.peek(0) {
                    self.store_jump(is_create, code_hash, depth, current_pc, jump_dest);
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
                        self.store_jump(is_create, code_hash, depth, current_pc, jump_dest);
                    }
                }
            }
            // A constructor copying from its initcode below the offset it is keyed by: key it by
            // the initcode before the copy.
            opcode::CODECOPY => {
                if let Some((bound, _)) = constructor
                    && let (Some(offset), Some(size)) = (stack.peek(1), stack.peek(2))
                    && !size.is_zero()
                    && let Ok(offset) = usize::try_from(offset)
                    && (1..bound).contains(&offset)
                {
                    self.constructors
                        .insert(code_hash, (offset, metadata_free_hash(&code[..offset])));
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

/// The `solc` key and the header of its 3-byte version value, which end solc's CBOR metadata.
const SOLC_VERSION_KEY: [u8; 6] = [0x64, b's', b'o', b'l', b'c', 0x43];

/// Runtime code keys by code hash, shared by all inspectors because keying hashes the code.
static RUNTIME_KEYS: LazyLock<RwLock<B256HashMap<B256>>> = LazyLock::new(Default::default);

/// Number of [`RUNTIME_KEYS`] entries at which it is cleared.
const MAX_RUNTIME_KEYS: usize = 1 << 16;

/// Returns the key of runtime code with hash `code_hash`, see [`metadata_free_hash`].
fn runtime_key(code_hash: B256, code: &[u8]) -> B256 {
    let cached =
        RUNTIME_KEYS.read().unwrap_or_else(PoisonError::into_inner).get(&code_hash).copied();
    cached.unwrap_or_else(|| {
        let key = metadata_free_hash(code);
        let mut keys = RUNTIME_KEYS.write().unwrap_or_else(PoisonError::into_inner);
        if keys.len() >= MAX_RUNTIME_KEYS {
            keys.clear();
        }
        keys.insert(code_hash, key);
        key
    })
}

/// Returns the offset below which a constructor with `initcode` is keyed before it copies from
/// it, and its key: the end of its last solc metadata, which precedes the arguments, else its
/// length.
fn initial_constructor(initcode_hash: B256, initcode: &[u8]) -> (usize, B256) {
    zero_solc_metadata(initcode)
        .map_or((initcode.len(), initcode_hash), |(code, end)| (end, keccak256(&code[..end])))
}

/// Returns the hash of `code` with its solc metadata zeroed.
fn metadata_free_hash(code: &[u8]) -> B256 {
    zero_solc_metadata(code).map_or_else(|| keccak256(code), |(code, _)| keccak256(code))
}

/// Returns `code` with each solc metadata in it that cannot execute zeroed, and the end of the
/// last one, if it has any.
fn zero_solc_metadata(code: &[u8]) -> Option<(Vec<u8>, usize)> {
    let metadata = code
        .windows(SOLC_VERSION_KEY.len())
        .enumerate()
        .filter(|(_, window)| *window == SOLC_VERSION_KEY)
        .filter_map(|(key, _)| {
            // The metadata ends with the 3-byte version and its 2-byte length.
            let end = key + SOLC_VERSION_KEY.len() + 5;
            Some(solc_metadata_start(code.get(..end)?)?..end)
        })
        .collect::<Vec<_>>();
    if metadata.is_empty() {
        return None;
    }
    let executable = executable_bytes(code, &metadata);
    let mut zeroed = None;
    for range in metadata.into_iter().filter(|range| !executable[range.clone()].contains(&true)) {
        let (code, last) = zeroed.get_or_insert_with(|| (code.to_vec(), 0));
        code[range.clone()].fill(0);
        *last = range.end;
    }
    zeroed
}

/// Returns which bytes of `code` can execute, opcodes and their immediates: the instructions
/// reached from its start or from a `JUMPDEST` without passing an instruction that halts or
/// jumps. A `JUMPDEST` in `metadata` with no executable byte before it in that metadata is not
/// counted, because solc never jumps into its metadata, but a hash in it often holds one.
fn executable_bytes(code: &[u8], metadata: &[Range<usize>]) -> Vec<bool> {
    let mut executable = vec![false; code.len()];
    let (mut pc, mut falls_through) = (0, true);
    while let Some(&op) = code.get(pc) {
        let next = if (opcode::PUSH1..=opcode::PUSH32).contains(&op) {
            (pc + usize::from(op - opcode::PUSH1) + 2).min(code.len())
        } else {
            pc + 1
        };
        let reached = falls_through
            || op == opcode::JUMPDEST
                && !metadata.iter().any(|range| {
                    range.contains(&pc) && !executable[range.start..pc].contains(&true)
                });
        if reached {
            executable[pc..next].fill(true);
        }
        falls_through = reached
            && !matches!(
                op,
                opcode::STOP
                    | opcode::JUMP
                    | opcode::RETURN
                    | opcode::REVERT
                    | opcode::INVALID
                    | opcode::SELFDESTRUCT
            );
        pc = next;
    }
    executable
}

/// Returns the start of the CBOR metadata that solc appends to `code`, if `code` ends with it: a
/// map that ends with the `solc` version, followed by its length as two big-endian bytes.
fn solc_metadata_start(code: &[u8]) -> Option<usize> {
    let &[.., high, low] = code else { return None };
    let start = code.len().checked_sub(2 + usize::from(u16::from_be_bytes([high, low])))?;
    let metadata = &code[start..code.len() - 2];
    let version_key = metadata.len().checked_sub(SOLC_VERSION_KEY.len() + 3)?;
    ((0xa1..=0xb7).contains(&metadata[0])
        && metadata[version_key..metadata.len() - 3] == SOLC_VERSION_KEY)
        .then_some(start)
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
            inspector.constructors.insert(a, (48, key_ab));
            inspector.constructors.insert(b, (48, key_ab));
            inspector.constructors.insert(c, (32, key_c));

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

    /// solc metadata with only the `solc` version, `version`.
    const fn solc_metadata(version: u8) -> [u8; 12] {
        [0xa1, 0x64, b's', b'o', b'l', b'c', 0x43, 0, 8, version, 0, 10]
    }

    #[test]
    fn runtime_code_is_keyed_without_its_solc_metadata() {
        let config = EdgeCovConfig::new(EdgeCovKind::CollisionFree, true);
        // Code that embeds another contract's metadata, then ends with its own.
        let hits = |embedded, own| {
            let code = [BRANCH, &solc_metadata(embedded), &solc_metadata(own)].concat();
            let (_, inspector) = inspect::<EthEvmNetwork, _>(
                TARGET,
                &code,
                U256::ONE,
                EdgeCovInspector::with_config(config),
            );
            inspector.dense_hits()
        };
        let code_hash = keccak256([BRANCH, &[0; 24]].concat());
        let edge = EdgeKey::new(code_hash, 1, 8, U256::from(10), true);
        assert_eq!(hits(24, 24), [EdgeCovHit { edge, count: 1 }]);
        assert_eq!(hits(30, 31), hits(24, 24));
    }

    #[test]
    fn pushed_constant_resembling_solc_metadata_is_hashed_as_code() {
        let config = EdgeCovConfig::new(EdgeCovKind::CollisionFree, true);
        // `BRANCH` up to its jump destination, then `PUSH12` of the metadata and `STOP`.
        let code = |version| [&BRANCH[..11], &[0x6b], &solc_metadata(version), &[0x00]].concat();
        for version in [24, 25] {
            let (_, inspector) = inspect::<EthEvmNetwork, _>(
                TARGET,
                &code(version),
                U256::ONE,
                EdgeCovInspector::with_config(config),
            );
            let edge = EdgeKey::new(keccak256(code(version)), 1, 8, U256::from(10), true);
            assert_eq!(inspector.dense_hits(), [EdgeCovHit { edge, count: 1 }]);
        }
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
        let code_hash = keccak256([&CONSTRUCTOR[..], &[0; 12]].concat());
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
}
