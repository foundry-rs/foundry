use super::*;

/// How one side of an equivalence check ended on one path.
struct EquivalenceEnd {
    /// Whether the top-level call returned successfully.
    success: bool,
    /// Return data on success, revert data otherwise (empty for exceptional halts).
    return_data: SymReturnData,
}

/// Symbolic transaction and block environment shared by both programs.
struct EquivalenceEnv {
    address: SymExpr,
    caller: SymExpr,
    origin: SymExpr,
    value: SymExpr,
    timestamp: SymExpr,
    number: SymExpr,
    prevrandao: SymExpr,
    gas_limit: SymExpr,
    basefee: SymExpr,
    blob_basefee: SymExpr,
    chain_id: SymExpr,
    slot_num: SymExpr,
    coinbase: SymExpr,
    gas_price: SymExpr,
    constraints: Vec<SymBoolExpr>,
}

impl EquivalenceEnv {
    fn new(cx: &mut SymCx, input: &SymbolicEquivalenceInput<'_>) -> Self {
        // The programs' account is the concrete account they are installed at, so that an address
        // the programs compute or read from calldata reaches their own code when it equals it.
        let address = SymExpr::constant(cx, address_word(input.address));
        let caller = SymExpr::var(cx, "env_caller");
        let origin = SymExpr::var(cx, "env_origin");
        let coinbase = SymExpr::var(cx, "env_coinbase");
        let value = match input.value {
            Some(value) => SymExpr::constant(cx, value),
            None => SymExpr::var(cx, "env_callvalue"),
        };
        let address_limit = U256::ONE << 160;
        let mut constraints = Vec::new();
        for word in [&address, &caller, &origin, &coinbase] {
            constraints.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, word, address_limit));
        }
        // The programs' own account and precompiles cannot call or originate transactions into the
        // programs.
        let mut excluded_callers = vec![input.address];
        excluded_callers.extend(possible_precompile_addresses(&input.executor));
        for &excluded in &excluded_callers {
            let excluded = SymExpr::constant(cx, address_word(excluded));
            for word in [&caller, &origin] {
                constraints.push(SymBoolExpr::eq(cx, excluded.clone(), word.clone()).not(cx));
            }
        }
        // Pre-existing accounts with non-EIP-7702 deployed contract code (such as the EIP-2935
        // history storage predeploy on Prague+) cannot originate transactions under EIP-3607.
        for &account in &input.executor.account_addresses {
            if excluded_callers.contains(&account) {
                continue;
            }
            let invalid_origin = input
                .executor
                .backend
                .basic(account)
                .ok()
                .flatten()
                .and_then(|info| info.code)
                .is_some_and(|code| !is_valid_origin_code(input.executor.spec_id, &code));
            if invalid_origin {
                let excluded = SymExpr::constant(cx, address_word(account));
                constraints.push(SymBoolExpr::eq(cx, excluded, origin.clone()).not(cx));
            }
        }
        let timestamp = SymExpr::var(cx, "env_timestamp");
        let number = SymExpr::var(cx, "env_number");
        let gas_limit = SymExpr::var(cx, "env_gaslimit");
        let basefee = SymExpr::var(cx, "env_basefee");
        let chain_id = SymExpr::var(cx, "env_chainid");
        let gas_price = SymExpr::var(cx, "env_gasprice");
        // Block and fee values fit in 64 bits on every chain, as revm stores them.
        for word in [&timestamp, &number, &gas_limit, &basefee, &chain_id] {
            constraints.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, word, U256::ONE << 64));
        }
        constraints.push(SymBoolExpr::cmp_word_const(
            cx,
            SymCmpOp::Ult,
            &gas_price,
            U256::ONE << 128,
        ));
        // Blocks have a slot number from Amsterdam on, which fits in 64 bits as well.
        let slot_num = if input.executor.spec_id >= SpecId::AMSTERDAM {
            let slot_num = SymExpr::var(cx, "env_slotnum");
            constraints.push(SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Ult,
                &slot_num,
                U256::ONE << 64,
            ));
            slot_num
        } else {
            SymExpr::zero(cx)
        };
        Self {
            address,
            caller,
            origin,
            value,
            timestamp,
            number,
            // No constraint bounds this value or the blob base fee, so a model may leave them open.
            prevrandao: SymExpr::replayable_input(cx, "env_prevrandao"),
            gas_limit,
            basefee,
            blob_basefee: SymExpr::replayable_input(cx, "env_blobbasefee"),
            chain_id,
            slot_num,
            coinbase,
            gas_price,
            constraints,
        }
    }
}

struct SymbolicEquivalenceCounterexample {
    calldata: Bytes,
    args: Vec<DynSolValue>,
    storage: Vec<SymbolicStorageAssignment>,
    env: SymbolicEquivalenceEnv,
    unknown_calls: usize,
    reads_origin: bool,
    unknown_codehash: bool,
}

impl SymbolicExecutor {
    /// Checks whether two runtime bytecodes behave identically for every modeled input.
    ///
    /// Both codes run at one account from the same symbolic pre-state on shared symbolic calldata
    /// and a shared symbolic environment: sender, origin, call value, block values, gas price, blob
    /// hashes, transient storage at entry, and the balances, code sizes and code hashes of accounts
    /// without known code. Each program reads its own unconstrained `GAS`. Calls into unknown code
    /// are abstracted as one fixed unknown function of their inputs, so equal calls of the two
    /// programs get equal answers.
    ///
    /// The programs are equivalent when every pair of feasible paths agrees on success and on
    /// return or revert data and, when both succeed, on the emitted logs and on the storage,
    /// balance, nonce and code of every account either one changed. Gas is not priced, so
    /// balances only move by value transfers and self-destructs.
    ///
    /// A counterexample is a solver model and must be replayed concretely before it is reported.
    pub fn run_equivalence(
        &mut self,
        input: SymbolicEquivalenceInput<'_>,
    ) -> SymbolicEquivalenceResult {
        self.reset_run_state(true);
        if input.code_a == input.code_b {
            return SymbolicEquivalenceResult::Equivalent { stats: self.stats_with_paths(0) };
        }
        if let Err(err) = self.solver.check_available() {
            return SymbolicEquivalenceResult::Incomplete {
                kind: err.stop_reason(),
                reason: err.to_string(),
                stats: self.stats_with_paths(0),
            };
        }

        self.equivalence = Some(EquivalenceMode {
            promise_no_reent: input.promise_no_reent,
            max_returndata: input.max_returndata,
            reads_gas: false,
            reads_block_hashes: false,
            reads_blob_hashes: false,
            uses_transient_storage: false,
            unknown_transaction: false,
            ignore_out_of_gas: input.ignore_out_of_gas,
        });
        let mut completed_paths = 0;
        let mut result = self.run_equivalence_pass(&input, &mut completed_paths);
        // A replay has no blob hashes and starts with empty transient storage, so the first pass
        // reads both as zero and finds the differences that a replay confirms. Only programs that
        // agree then and use either need the second pass, in which they are unknown.
        if matches!(result, Ok(None))
            && self.deferred_incomplete.is_none()
            && let Some(mode) = &mut self.equivalence
            && (mode.reads_blob_hashes || mode.uses_transient_storage)
        {
            mode.reset_reads();
            mode.unknown_transaction = true;
            let mut unknown_paths = 0;
            result = self.run_equivalence_pass(&input, &mut unknown_paths);
            completed_paths += unknown_paths;
        }
        self.equivalence_side_a_calls = None;
        let mode = self.equivalence.take();
        let reads_gas = mode.is_some_and(|mode| mode.reads_gas);
        let reads_block_hashes = mode.is_some_and(|mode| mode.reads_block_hashes);
        let reads_blob_hashes =
            mode.is_some_and(|mode| mode.unknown_transaction && mode.reads_blob_hashes);
        let uses_transient_storage =
            mode.is_some_and(|mode| mode.unknown_transaction && mode.uses_transient_storage);
        let stats = self.stats_with_paths(completed_paths);
        match result {
            Ok(Some(counterexample)) => SymbolicEquivalenceResult::Counterexample {
                calldata: counterexample.calldata,
                args: counterexample.args,
                storage: counterexample.storage,
                env: Box::new(counterexample.env),
                unknown_calls: counterexample.unknown_calls,
                reads_gas,
                reads_block_hashes,
                reads_blob_hashes,
                uses_transient_storage,
                reads_origin: counterexample.reads_origin,
                unknown_codehash: counterexample.unknown_codehash,
                stats,
            },
            Ok(None) => match self.deferred_incomplete() {
                Some((kind, reason)) => {
                    SymbolicEquivalenceResult::Incomplete { kind, reason, stats }
                }
                None => SymbolicEquivalenceResult::Equivalent { stats },
            },
            Err(err) => {
                let (kind, reason) = self.incomplete_reason(&err);
                SymbolicEquivalenceResult::Incomplete { kind, reason, stats }
            }
        }
    }

    /// Compares the programs on all of their paths, once more with merged loop exits when the paths
    /// exceed the limit, and again while a pass finds out too late at which constant addresses the
    /// programs may have created contracts.
    fn run_equivalence_pass(
        &mut self,
        input: &SymbolicEquivalenceInput<'_>,
        completed_paths: &mut usize,
    ) -> Result<Option<SymbolicEquivalenceCounterexample>, SymbolicError> {
        let result = match self.run_equivalence_inner(input, completed_paths) {
            Err(err)
                if err.is_path_limit()
                    && self.loop_merge.candidate_seen()
                    && self.config.loop_bound.is_none()
                    && self.check_timeout().is_ok() =>
            {
                self.retry_equivalence_with_merged_loop_exits(input, err, completed_paths)
            }
            result => result,
        };
        if !self.cx.repeat_pass() {
            return result;
        }
        self.deferred_incomplete = None;
        self.cut_loops.clear();
        *completed_paths = 0;
        if let Some(mode) = &mut self.equivalence {
            mode.reset_reads();
        }
        let next = self.run_equivalence_pass(input, completed_paths);
        let undecided =
            next.is_err() || (matches!(next, Ok(None)) && self.deferred_incomplete.is_some());
        // Replay decides whether the counterexample of a pass that started over is real.
        if undecided && matches!(result, Ok(Some(_))) { result } else { next }
    }

    /// Reruns an equivalence check that exceeded the path limit with pure loop-exit merging
    /// enabled. The first path-limit error stands unless the second pass proves equivalence or
    /// finds a counterexample candidate.
    fn retry_equivalence_with_merged_loop_exits(
        &mut self,
        input: &SymbolicEquivalenceInput<'_>,
        first_err: SymbolicError,
        completed_paths: &mut usize,
    ) -> Result<Option<SymbolicEquivalenceCounterexample>, SymbolicError> {
        debug!(completed_paths = *completed_paths, "retrying equivalence with merged loop exits");
        let first_deferred = self.deferred_incomplete.take();
        if let Some(mode) = &mut self.equivalence {
            mode.reset_reads();
        }
        self.loop_merge.set_enabled(true);
        let mut merged_paths = 0;
        let merged = self.run_equivalence_inner(input, &mut merged_paths);
        self.loop_merge.set_enabled(false);
        *completed_paths += merged_paths;
        let decided = matches!(&merged, Ok(Some(_)))
            || (matches!(&merged, Ok(None)) && self.deferred_incomplete.is_none());
        if decided {
            merged
        } else {
            debug!(merged_paths, "merged loop exits left equivalence check undecided");
            self.deferred_incomplete = first_deferred;
            Err(first_err)
        }
    }

    fn run_equivalence_inner(
        &mut self,
        input: &SymbolicEquivalenceInput<'_>,
        completed_paths: &mut usize,
    ) -> Result<Option<SymbolicEquivalenceCounterexample>, SymbolicError> {
        let code_a = SymCode::from_bytecode(&mut self.cx, &Bytecode::new_raw(input.code_a.clone()));
        let code_b = SymCode::from_bytecode(&mut self.cx, &Bytecode::new_raw(input.code_b.clone()));
        // The key of a mapping entry whose slot the optimizer folded may be in neither code.
        self.folded_slots = FoldedSlots::for_equivalence(&mut self.cx, [&code_a, &code_b]);
        self.cx.unknown_slots_may_alias = true;
        let env = EquivalenceEnv::new(&mut self.cx, input);
        // No account could pay such a value, which would leave no call to compare.
        if below_ether_supply(&mut self.cx, &env.value).as_const() == Some(false) {
            return Err(SymbolicError::Unsupported("call value of 2^128 wei or more"));
        }

        let max = self.config.max_calldata_bytes as usize;
        let calldatas = match input.function {
            Some(function) => SymbolicCalldata::variants(function, &self.config, &mut self.cx)?,
            None if input.calldata_lengths.iter().any(|len| *len > max)
                || (input.calldata_lengths.is_empty() && input.max_calldata > max) =>
            {
                return Err(SymbolicError::Unsupported(
                    "symbolic calldata size exceeds configured max",
                ));
            }
            None if input.calldata_lengths.is_empty() => {
                vec![SymbolicCalldata::symbolic_size(&mut self.cx, input.max_calldata, "calldata")]
            }
            None => input
                .calldata_lengths
                .iter()
                .map(|len| SymbolicCalldata::raw(&mut self.cx, *len, "calldata"))
                .collect(),
        };

        if self.config.unbounded && input.function.is_none() {
            self.defer_incomplete("bounded raw calldata length in unbounded proof mode");
        }
        for calldata in calldatas {
            self.check_timeout()?;
            if self.config.unbounded && calldata.has_bounded_dynamic_length() {
                self.defer_incomplete("bounded dynamic ABI input length in unbounded proof mode");
            }
            let root_a = self.equivalence_root(input, &env, calldata.clone(), &code_a)?;
            let mut side_a = SequenceCall {
                code: code_a.clone(),
                worklist: VecDeque::from([root_a]),
                deferred_worklist: VecDeque::new(),
            };
            while let Some(outcome_a) = {
                self.equivalence_side_a_calls = None;
                self.execute_sequence_call_next(&input.executor, &mut side_a, completed_paths)?
            } {
                let end_a = self.equivalence_end(&outcome_a);
                let state_a = outcome_a.state;

                // B starts from the same pre-state, constrained to A's path, and its fresh
                // symbols come after A's. When B reaches an unknown call whose inputs and ordinal
                // match one of A's calls, B reuses A's result symbols directly so branches that
                // contradict A's path are pruned immediately.
                let mut root_b = self.equivalence_root(input, &env, calldata.clone(), &code_b)?;
                root_b.take_noncommitting_check_state(&mut state_a.clone());
                self.equivalence_side_a_calls = (!state_a.unknown_calls.is_empty())
                    .then(|| Arc::from(state_a.unknown_calls.as_slice()));
                let mut side_b = SequenceCall {
                    code: code_b.clone(),
                    worklist: VecDeque::from([root_b]),
                    deferred_worklist: VecDeque::new(),
                };
                while let Some(outcome_b) =
                    self.execute_sequence_call_next(&input.executor, &mut side_b, completed_paths)?
                {
                    self.check_timeout()?;
                    let end_b = self.equivalence_end(&outcome_b);
                    let mut state_b = outcome_b.state;
                    // A side settles an address alias, such as the caller's once a CALL-family
                    // opcode reached it, only on a later CALL-family opcode after fixing the
                    // word, so both settle here under B's constraints, which extend A's, to
                    // compare the same accounts. Only successful paths compare accounts.
                    let mut state_a = state_a.clone();
                    if end_a.success && end_b.success {
                        // Different success or return data needs no account comparison, and
                        // settling may stop the check, so it is decided first.
                        if let Some(found) = self.equivalence_output_mismatch(
                            input,
                            &env,
                            &calldata,
                            (&state_a, &state_b),
                            (&end_a, &end_b),
                        )? {
                            return Ok(Some(found));
                        }
                        state_b.settle_fixed_addresses(&mut self.cx, &input.executor)?;
                        let constraints_a = std::mem::replace(
                            &mut state_a.constraints,
                            state_b.constraints.clone(),
                        );
                        state_a.settle_fixed_addresses(&mut self.cx, &input.executor)?;
                        state_a.constraints = constraints_a;
                        self.align_symbolic_created_accounts(
                            &input.executor,
                            &state_a,
                            &mut state_b,
                        )?;
                        // Both transactions end before their states are compared, which deletes
                        // the accounts they self-destructed.
                        let executor = &input.executor;
                        for world in [&mut state_a.world, &mut state_b.world] {
                            world.burn_deleted_balances(&mut self.cx, executor)?;
                            world.clear_transaction_scoped_state(&mut self.cx, executor);
                        }
                        state_b.constraints.extend(state_a.world.take_account_constraints());
                        state_b.link_account_constraints();
                    }
                    let mismatch = self.equivalence_mismatch(
                        &input.executor,
                        &mut state_a,
                        &end_a,
                        &mut state_b,
                        &end_b,
                    )?;
                    if let Some(found) = self.equivalence_counterexample(
                        input,
                        &env,
                        &calldata,
                        (&state_a, &state_b),
                        mismatch,
                    )? {
                        return Ok(Some(found));
                    }
                }
                self.equivalence_side_a_calls = None;
            }
        }
        Ok(None)
    }

    /// Aligns contracts created on side B with matching side-A accounts when the path constraints
    /// prove their address words are equal. A contract with a symbolic `CREATE2` address is at a
    /// placeholder account, unless the path fixed the address before the creation.
    fn align_symbolic_created_accounts(
        &mut self,
        executor: &ExecutorView<'_>,
        state_a: &PathState,
        state_b: &mut PathState,
    ) -> Result<(), SymbolicError> {
        let created_a = state_a.world.created_account_addresses();
        let created_b = state_b.world.created_account_addresses();
        if created_a.is_empty() || created_b.is_empty() {
            return Ok(());
        }
        let mut unmatched_a = created_a
            .iter()
            .copied()
            .filter(|addr| !created_b.contains(addr))
            .map(|addr| (addr, state_a.world.word_for_address(&mut self.cx, addr)))
            .collect::<Vec<_>>();
        if unmatched_a.is_empty() {
            return Ok(());
        }
        let unmatched_b = created_b
            .iter()
            .copied()
            .filter(|addr| !created_a.contains(addr))
            .map(|addr| (addr, state_b.world.word_for_address(&mut self.cx, addr)))
            .collect::<Vec<_>>();
        if unmatched_b.is_empty() {
            return Ok(());
        }
        let mut base_constraints = state_b.constraints.clone();
        base_constraints.extend(self.unknown_call_axioms(
            executor,
            &state_a.unknown_calls,
            &state_b.unknown_calls,
        )?);
        for (addr_b, word_b) in unmatched_b {
            let word_b_addr = word_b.clone().address_operand(&mut self.cx);
            let mut matched = None;
            for (idx, (addr_a, word_a)) in unmatched_a.iter().enumerate() {
                if state_b.world.representative_holds_state(*addr_a)
                    || state_b.unknown_calls.iter().any(|call| {
                        call.caller == *addr_a
                            || call.caller_world.representative_holds_state(*addr_a)
                    })
                {
                    continue;
                }
                let word_a_addr = word_a.clone().address_operand(&mut self.cx);
                let same = SymBoolExpr::eq(&mut self.cx, word_a_addr, word_b_addr.clone());
                if same.as_const() == Some(false) {
                    continue;
                }
                let mut check = base_constraints.clone();
                check.push(same.not(&mut self.cx));
                if matches!(self.is_sat_with_state(state_b, &check), Ok(false)) {
                    matched = Some(idx);
                    break;
                }
            }
            if let Some(idx) = matched {
                let (addr_a, _) = unmatched_a.remove(idx);
                state_b.world.settle_symbolic_address(&word_b, addr_b, Some(addr_a));
                for call in &mut state_b.unknown_calls {
                    if call.caller == addr_b {
                        call.caller = addr_a;
                    }
                    if call.caller_world.representative_holds_state(addr_b) {
                        call.caller_world.settle_symbolic_address(&word_b, addr_b, Some(addr_a));
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns a counterexample where two successful paths return different data, checked before
    /// settlement since it compares no accounts.
    fn equivalence_output_mismatch(
        &mut self,
        input: &SymbolicEquivalenceInput<'_>,
        env: &EquivalenceEnv,
        calldata: &SymbolicCalldata,
        (state_a, state_b): (&PathState, &PathState),
        (end_a, end_b): (&EquivalenceEnd, &EquivalenceEnd),
    ) -> Result<Option<SymbolicEquivalenceCounterexample>, SymbolicError> {
        let mismatch = bytes_mismatch(
            &mut self.cx,
            (&end_a.return_data.len_word, &end_a.return_data.bytes),
            (&end_b.return_data.len_word, &end_b.return_data.bytes),
        );
        self.equivalence_counterexample(input, env, calldata, (state_a, state_b), mismatch)
    }

    /// Returns a counterexample when `mismatch` is feasible on the pair of paths, with unknown
    /// code answering both programs alike.
    fn equivalence_counterexample(
        &mut self,
        input: &SymbolicEquivalenceInput<'_>,
        env: &EquivalenceEnv,
        calldata: &SymbolicCalldata,
        (state_a, state_b): (&PathState, &PathState),
        mismatch: SymBoolExpr,
    ) -> Result<Option<SymbolicEquivalenceCounterexample>, SymbolicError> {
        if mismatch.as_const() == Some(false) {
            return Ok(None);
        }
        let mut constraints = state_b.constraints.clone();
        constraints.extend(self.unknown_call_axioms(
            &input.executor,
            &state_a.unknown_calls,
            &state_b.unknown_calls,
        )?);
        constraints.push(mismatch);
        constraints.extend(self.unknown_call_effect_axioms(
            &input.executor,
            &constraints,
            state_a,
            state_b,
        )?);
        constraints.extend(self.unknown_account_axioms(&constraints, state_a, state_b));
        match self.is_sat_with_state(state_b, &constraints) {
            Ok(true) => self
                .materialize_equivalence(
                    input,
                    env,
                    calldata,
                    (state_a, state_b),
                    &constraints,
                    state_a.unknown_calls.len() + state_b.unknown_calls.len(),
                )
                .map(Some),
            Ok(false) => Ok(None),
            Err(SymbolicError::SolverUnknown) => {
                self.defer_solver_unknown();
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn equivalence_root(
        &mut self,
        input: &SymbolicEquivalenceInput<'_>,
        env: &EquivalenceEnv,
        calldata: SymbolicCalldata,
        code: &SymCode,
    ) -> Result<PathState, SymbolicError> {
        let cx = &mut self.cx;
        // The sender's address is symbolic, so no real account, such as Foundry's default sender,
        // stands for it.
        let sender = env.caller.representative_symbolic_address();
        let mut root = PathState::new(cx, input.address, sender, U256::ZERO, calldata, false);
        root.apply_executor_env(cx, &input.executor)?;
        // Equivalence mode runs without forks or cheatcodes, so Foundry's default persistent
        // accounts (`CHEATCODE_ADDRESS`, `DEFAULT_CREATE2_DEPLOYER`, `CALLER`) are ordinary
        // accounts and must not block alias settlement.
        root.persistent_accounts.clear();
        root.world.set_storage_layout(self.config.storage_layout);
        root.world.set_unbounded(self.config.unbounded);
        root.world.clear_transaction_scoped_state(cx, &input.executor);
        if self.equivalence.is_some_and(|mode| mode.unknown_transaction) {
            root.world.enable_unknown_transient_storage();
        }
        root.world.install_code(input.address, code.clone());
        root.world.enable_symbolic_accounts();
        root.world.set_origin_word(env.origin.clone());
        if input.executor.spec_id >= SpecId::SPURIOUS_DRAGON {
            root.world.set_non_empty_nonce_words(vec![env.caller.clone(), env.origin.clone()]);
        }

        root.frame.address_word = env.address.clone();
        root.frame.caller_word = env.caller.clone();
        root.frame.callvalue = env.value.clone();
        root.origin_word = env.origin.clone();
        root.gas_price = env.gas_price.clone();
        root.block.timestamp = env.timestamp.clone();
        root.block.number = env.number.clone();
        root.block.difficulty = env.prevrandao.clone();
        root.block.gaslimit = env.gas_limit.clone();
        root.block.basefee = env.basefee.clone();
        root.block.blob_basefee = env.blob_basefee.clone();
        root.block.chain_id = env.chain_id.clone();
        root.block.slot_num = env.slot_num.clone();
        root.block.coinbase_word = Some(env.coinbase.clone());
        root.constraints.extend(env.constraints.iter().cloned());
        // Record every log so both sides' emitted events can be compared.
        root.recorded_logs = Some(Vec::new());

        // Read first, the balance of the programs' account is one symbol however it is named.
        root.balance(cx, &input.executor, input.address)?;
        // The sender pays the call value, which it must hold, to the programs' account.
        if env.value.as_const() != Some(U256::ZERO) {
            let balance = root.balance_word(cx, &input.executor, env.caller.clone())?;
            let can_pay = SymBoolExpr::cmp(cx, SymCmpOp::Uge, balance, env.value.clone());
            root.constraints.push(can_pay);
            root.world.change_balance(cx, &env.caller, SymBinOp::Sub, env.value.clone());
            root.world.change_balance(cx, &env.address, SymBinOp::Add, env.value.clone());
        }
        Ok(root)
    }

    fn equivalence_end(&mut self, outcome: &CallOutcome) -> EquivalenceEnd {
        // Assertion-style reverts are ordinary reverts here: only the revert data matters.
        let return_data = match outcome.status {
            CallStatus::ExceptionalHalt => SymReturnData::empty(&mut self.cx),
            CallStatus::Success | CallStatus::Revert | CallStatus::Failure => {
                outcome.state.return_data.clone()
            }
        };
        EquivalenceEnd { success: matches!(outcome.status, CallStatus::Success), return_data }
    }

    /// Returns the condition under which two completed paths are observably different.
    fn equivalence_mismatch(
        &mut self,
        executor: &ExecutorView<'_>,
        state_a: &mut PathState,
        end_a: &EquivalenceEnd,
        state_b: &mut PathState,
        end_b: &EquivalenceEnd,
    ) -> Result<SymBoolExpr, SymbolicError> {
        if end_a.success != end_b.success {
            return Ok(SymBoolExpr::constant(&mut self.cx, true));
        }
        let mut diffs = vec![bytes_mismatch(
            &mut self.cx,
            (&end_a.return_data.len_word, &end_a.return_data.bytes),
            (&end_b.return_data.len_word, &end_b.return_data.bytes),
        )];
        if !end_a.success {
            return Ok(SymBoolExpr::or(&mut self.cx, diffs));
        }

        let logs_a = state_a.recorded_logs.clone().unwrap_or_default();
        let logs_b = state_b.recorded_logs.clone().unwrap_or_default();
        let logs_differ = self.logs_mismatch(&logs_a, &logs_b);
        if logs_differ.as_const() == Some(true) {
            return Ok(logs_differ);
        }
        diffs.push(logs_differ);

        diffs.push(self.world_mismatch(executor, &mut state_a.world, &mut state_b.world)?);
        let left = state_a.world.unknown_world(&mut self.cx);
        let right = state_b.world.unknown_world(&mut self.cx);
        diffs.push(SymBoolExpr::eq(&mut self.cx, left, right).not(&mut self.cx));
        Ok(SymBoolExpr::or(&mut self.cx, diffs))
    }

    /// Returns the condition under which two worlds differ in the storage, transient storage,
    /// balance, nonce or code of an account that either one changed. They share one pre-state, so
    /// no other account can differ.
    fn world_mismatch(
        &mut self,
        executor: &ExecutorView<'_>,
        world_a: &mut SymbolicWorld,
        world_b: &mut SymbolicWorld,
    ) -> Result<SymBoolExpr, SymbolicError> {
        let mut diffs = Vec::new();
        for account in union(world_a.nonce_addresses(), world_b.nonce_addresses()) {
            if world_a.nonce(executor, account)? != world_b.nonce(executor, account)? {
                return Ok(SymBoolExpr::constant(&mut self.cx, true));
            }
        }
        for address in union(world_a.storage_write_addresses(), world_b.storage_write_addresses()) {
            let keys =
                union(world_a.storage_write_keys(address), world_b.storage_write_keys(address));
            for key in keys {
                let concrete = key.as_const();
                let left = world_a.sload(&mut self.cx, executor, address, key.clone(), concrete)?;
                let right = world_b.sload(&mut self.cx, executor, address, key, concrete)?;
                diffs.push(SymBoolExpr::eq(&mut self.cx, left, right).not(&mut self.cx));
            }
        }
        for (address, key) in
            union(world_a.transient_write_slots(), world_b.transient_write_slots())
        {
            let left = world_a.tload(&mut self.cx, address, key.clone());
            let right = world_b.tload(&mut self.cx, address, key);
            diffs.push(SymBoolExpr::eq(&mut self.cx, left, right).not(&mut self.cx));
        }
        for word in union(world_a.changed_balances(), world_b.changed_balances()) {
            let left = world_a.balance_change(&mut self.cx, &word);
            let right = world_b.balance_change(&mut self.cx, &word);
            diffs.push(SymBoolExpr::eq(&mut self.cx, left, right).not(&mut self.cx));
        }
        for account in
            union(world_a.created_account_addresses(), world_b.created_account_addresses())
        {
            let code_a = world_a.extcode(&mut self.cx, executor, account)?;
            let code_b = world_b.extcode(&mut self.cx, executor, account)?;
            if code_a == code_b {
                continue;
            }
            if code_a.len() != code_b.len() {
                return Ok(SymBoolExpr::constant(&mut self.cx, true));
            }
            let bytes_a = code_a.read_byte_exprs(&mut self.cx, 0, code_a.len());
            let bytes_b = code_b.read_byte_exprs(&mut self.cx, 0, code_b.len());
            for (left, right) in bytes_a.into_iter().zip(bytes_b) {
                diffs.push(SymBoolExpr::eq(&mut self.cx, left, right).not(&mut self.cx));
            }
        }
        Ok(SymBoolExpr::or(&mut self.cx, diffs))
    }

    /// Returns the condition under which two runs emitted different logs. The log of an ether
    /// transfer (EIP-7708) stands for none where it holds no ether.
    fn logs_mismatch(
        &mut self,
        mut logs_a: &[SymbolicLog],
        mut logs_b: &[SymbolicLog],
    ) -> SymBoolExpr {
        let cx = &mut self.cx;
        // Equal logs at either end stand for none in both runs or in neither.
        while let ([log_a, rest_a @ ..], [log_b, rest_b @ ..]) = (logs_a, logs_b)
            && log_a == log_b
        {
            (logs_a, logs_b) = (rest_a, rest_b);
        }
        while let ([rest_a @ .., log_a], [rest_b @ .., log_b]) = (logs_a, logs_b)
            && log_a == log_b
        {
            (logs_a, logs_b) = (rest_a, rest_b);
        }
        // Each log with whether it was emitted and the number of logs emitted before it.
        let [(logs_a, count_a), (logs_b, count_b)] = [logs_a, logs_b].map(|logs| {
            let mut count = SymExpr::zero(cx);
            let logs = logs
                .iter()
                .map(|log| {
                    let emitted = log.is_absent(cx).not(cx);
                    let one = SymExpr::bool_word(cx, emitted.clone());
                    let next = SymExpr::binop(cx, SymBinOp::Add, count.clone(), one);
                    (log, emitted, std::mem::replace(&mut count, next))
                })
                .collect::<Vec<_>>();
            (logs, count)
        });
        // The runs differ in the number of their logs, or in two logs at the same position.
        let mut diffs = vec![SymBoolExpr::eq(cx, count_a, count_b).not(cx)];
        for (log_a, emitted_a, before_a) in &logs_a {
            for (log_b, emitted_b, before_b) in &logs_b {
                let paired = SymBoolExpr::eq(cx, before_a.clone(), before_b.clone());
                if paired.as_const() != Some(false) {
                    let differ = log_mismatch(cx, log_a, log_b);
                    let conditions = vec![emitted_a.clone(), emitted_b.clone(), paired, differ];
                    diffs.push(SymBoolExpr::and(cx, conditions));
                }
            }
        }
        SymBoolExpr::or(cx, diffs)
    }

    /// Abstracts a call into unknown code: its success, return data and, for a state-changing
    /// call, the ether it sends back and the new state of unknown code are fresh symbols, tied
    /// across the two programs by [`Self::unknown_call_axioms`].
    #[expect(clippy::too_many_arguments)]
    pub(super) fn call_unknown_code(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        kind: CallKind,
        to: Address,
        caller: Address,
        target: SymExpr,
        value: SymExpr,
        gas: SymExpr,
        input: SymBytes,
        input_len: SymExpr,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<StepOutcome, SymbolicError> {
        let mode =
            self.equivalence.expect("unknown calls are only abstracted in equivalence checks");
        let changes_state = match kind {
            CallKind::StaticCall => false,
            CallKind::Call if state.is_static => false,
            CallKind::Call if mode.promise_no_reent => true,
            CallKind::Call => {
                return Err(SymbolicError::Unsupported(
                    "CALL into unknown code, which may re-enter (pass --promise-no-reent)",
                ));
            }
            CallKind::DelegateCall | CallKind::CallCode => {
                return Err(SymbolicError::Unsupported(
                    "DELEGATECALL or CALLCODE into unknown code",
                ));
            }
        };
        let opcode = if changes_state { opcode::CALL } else { opcode::STATICCALL };
        let max = mode.max_returndata;
        let world = state.world.unknown_world(&mut self.cx);
        let caller_world = state.world.clone();
        let gas_limit = self.has_explicit_gas_limit(&gas).then_some(gas);

        let pending_inputs = UnknownCallInputs {
            opcode,
            caller,
            world: &world,
            target: &target,
            value: &value,
            gas_limit: gas_limit.as_ref(),
            input_len: &input_len,
            input: &input,
            caller_world: &caller_world,
        };
        let ordinal = self.unknown_call_ordinal(executor, &state.unknown_calls, &pending_inputs)?;
        let matched_a =
            self.matching_side_a_unknown_call(executor, state, &pending_inputs, &ordinal)?;

        let cx = &mut self.cx;
        let (success, output_len, output, world_after, ether_in) = if let Some(prior) = matched_a {
            debug_assert_eq!(prior.world_after.is_some(), changes_state);
            debug_assert_eq!(prior.ether_in.is_some(), changes_state);
            (prior.success, prior.output_len, prior.output, prior.world_after, prior.ether_in)
        } else {
            let success = state.fresh_word(cx, "unknown_call_success");
            state.constraints.push(SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Ule,
                &success,
                U256::ONE,
            ));
            let output_len = state.fresh_word(cx, "unknown_call_output_len");
            state.constraints.push(SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Ule,
                &output_len,
                U256::from(max),
            ));
            let words = (0..max.div_ceil(32))
                .map(|_| {
                    let word = state.fresh_word(cx, "unknown_call_output");
                    SymBytes::word(cx, word)
                })
                .collect::<Vec<_>>();
            let output = SymBytes::concat(cx, words).slice_concrete(cx, 0, max);
            let output = SymBytes::sized(cx, output, output_len.clone(), max);
            let (world_after, ether_in) = if changes_state {
                let world_after = state.fresh_word(cx, "unknown_world");
                let ether_in = state.fresh_word(cx, "unknown_call_ether_in");
                state.constraints.push(below_ether_supply(cx, &ether_in));
                (Some(world_after), Some(ether_in))
            } else {
                (None, None)
            };
            (success, output_len, output, world_after, ether_in)
        };

        if let (Some(world_after), Some(ether_in)) = (&world_after, &ether_in) {
            // The callee gets the value if the call succeeds, and may send the caller ether
            // without running the caller's code, such as by self-destructing.
            let failed = SymBoolExpr::eq_word_const(cx, &success, U256::ZERO);
            let zero = SymExpr::zero(cx);
            let moved = SymExpr::ite(cx, failed, zero, value.clone());
            let caller_word = state.world.word_for_address(cx, caller).address_operand(cx);
            if to != caller
                && state.observes_transfer_logs(executor)
                && moved.as_const() != Some(U256::ZERO)
            {
                // A failed call moves no ether, so its log stands for none.
                let mut log =
                    SymbolicLog::transfer(cx, caller_word.clone(), target.clone(), moved.clone());
                log.unknown_world = Some(world.clone());
                state.record_log(cx, log)?;
            }
            state.world.change_balance(cx, &caller_word, SymBinOp::Sub, moved.clone());
            state.world.change_balance(cx, &target, SymBinOp::Add, moved);
            state.world.change_balance(cx, &caller_word, SymBinOp::Add, ether_in.clone());
            state.world.record_symbolic_code_account(caller_word, caller);
            state.world.record_symbolic_code_account(target.clone(), to);
            state.world.record_unknown_account_change(caller, world_after.clone());
        }

        state.unknown_calls.push(UnknownCall {
            opcode,
            caller,
            world,
            target,
            value,
            gas_limit,
            input_len,
            input,
            caller_world,
            ordinal,
            success: success.clone(),
            output_len: output_len.clone(),
            output: output.clone(),
            world_after,
            ether_in,
        });
        state.return_data = SymReturnData { len_word: output_len, bytes: output };
        state.copy_call_output_offset(cx, out_offset, out_size)?;
        state.stack.push(success)?;
        Ok(StepOutcome::Continue)
    }

    /// Returns whether the check compares the gas limit of a call, which it does for explicit ones
    /// unless it compares the programs modulo gas. The cost of a program is not modeled, so a limit
    /// that depends on `GAS` stands for all of the gas left, as does one that no program can reach.
    pub(super) fn has_explicit_gas_limit(&self, gas: &SymExpr) -> bool {
        if self.equivalence.is_none_or(|mode| mode.ignore_out_of_gas)
            || gas.as_const().is_some_and(|gas| gas > U256::from(u64::MAX))
        {
            return false;
        }
        let mut vars = SymbolicVars::default();
        gas.collect_eval_vars(&mut vars);
        !vars.iter().any(|&symbol| self.cx.symbol_name(symbol).starts_with("gas_"))
    }

    /// Finds a call on side A's current path whose inputs and ordinal are guaranteed equal to the
    /// pending call on side B, allowing side B to reuse its result symbols directly.
    fn matching_side_a_unknown_call(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        inputs: &UnknownCallInputs<'_>,
        ordinal: &SymExpr,
    ) -> Result<Option<UnknownCall>, SymbolicError> {
        let Some(calls_a) = self.equivalence_side_a_calls.clone() else {
            return Ok(None);
        };
        let preferred = state.unknown_calls.len();
        let order = (preferred < calls_a.len())
            .then_some(preferred)
            .into_iter()
            .chain((0..calls_a.len()).filter(move |&idx| idx != preferred));

        let mut candidates = Vec::new();
        for idx in order {
            let prior = &calls_a[idx];
            if prior.opcode != inputs.opcode || prior.caller != inputs.caller {
                continue;
            }
            let same_ordinal =
                SymBoolExpr::eq(&mut self.cx, prior.ordinal.clone(), ordinal.clone());
            if same_ordinal.as_const() == Some(false) {
                continue;
            }
            let same_inputs = self.unknown_inputs_equal_parts(
                executor,
                &UnknownCallInputs::from_call(prior),
                inputs,
            )?;
            if same_inputs.as_const() == Some(false) {
                continue;
            }
            let same_call = SymBoolExpr::and(&mut self.cx, vec![same_inputs, same_ordinal]);
            match same_call.as_const() {
                Some(true) => return Ok(Some(prior.clone())),
                Some(false) => {}
                None => candidates.push((idx, same_call)),
            }
        }
        for (idx, same_call) in candidates {
            if state.constrained_bool(&mut self.cx, &same_call) == Some(true) {
                return Ok(Some(calls_a[idx].clone()));
            }
        }
        Ok(None)
    }

    /// Returns constraints encoding that a call into an unknown account changes nothing beyond the
    /// value it transfers when it fails or when the account is codeless at that point. The latter
    /// also succeeds with empty return data, except for precompiles, whose `EXTCODESIZE` is zero.
    ///
    /// Only constrains calls that failed under `constraints`, or whose target's `codesize_*` symbol
    /// appears in them, so other paths pay nothing.
    fn unknown_call_effect_axioms(
        &mut self,
        executor: &ExecutorView<'_>,
        constraints: &[SymBoolExpr],
        state_a: &PathState,
        state_b: &PathState,
    ) -> Result<Vec<SymBoolExpr>, SymbolicError> {
        if state_a.unknown_calls.is_empty() && state_b.unknown_calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut path_vars = SymbolicVars::default();
        for constraint in constraints {
            constraint.collect_vars(&mut path_vars);
        }
        let reads_codesize =
            path_vars.iter().any(|&sym| self.cx.symbol_name(sym).starts_with("codesize_"));

        let precompile_ranges = address_ranges(possible_precompile_addresses(executor));
        // Those of the hardfork change no state.
        let stateful_precompile_ranges = address_ranges(executor.network_precompiles.clone());
        let mut axioms = Vec::new();
        let mut seen = HashSet::<(SymExpr, SymExpr)>::default();
        for call in state_a.unknown_calls.iter().chain(&state_b.unknown_calls) {
            let key = (call.success.clone(), call.output_len.clone());
            if seen.contains(&key) {
                continue;
            }
            let mut unchanged = Vec::new();
            if let (Some(world_after), Some(ether_in)) = (&call.world_after, &call.ether_in) {
                unchanged.push(SymBoolExpr::eq(
                    &mut self.cx,
                    world_after.clone(),
                    call.world.clone(),
                ));
                unchanged.push(SymBoolExpr::eq_word_const(&mut self.cx, ether_in, U256::ZERO));
            }
            let unchanged = SymBoolExpr::and(&mut self.cx, unchanged);
            let failed = SymBoolExpr::eq_word_const(&mut self.cx, &call.success, U256::ZERO);
            if state_b.constrained_bool(&mut self.cx, &failed) == Some(true) {
                axioms.push(unchanged.clone());
            }
            if !reads_codesize {
                continue;
            }
            let mut world = call.caller_world.clone();
            let codesize = world.extcode_size_word(&mut self.cx, executor, call.target.clone())?;
            // The size at the call may only be tied to `constraints` through earlier or later
            // sizes.
            let size_constraints = world.take_account_constraints();
            let mut cs_vars = SymbolicVars::default();
            codesize.collect_eval_vars(&mut cs_vars);
            for constraint in &size_constraints {
                constraint.collect_vars(&mut cs_vars);
            }
            if !cs_vars.iter().any(|&sym| {
                path_vars.contains(&sym) && self.cx.symbol_name(sym).starts_with("codesize_")
            }) {
                continue;
            }
            seen.insert(key);
            axioms.extend(size_constraints);
            let no_code = SymBoolExpr::eq_word_const(&mut self.cx, &codesize, U256::ZERO);
            let target = call.target.clone().address_operand(&mut self.cx);
            let succeeds = vec![
                SymBoolExpr::eq_word_const(&mut self.cx, &call.success, U256::ONE),
                SymBoolExpr::eq_word_const(&mut self.cx, &call.output_len, U256::ZERO),
            ];
            let succeeds = SymBoolExpr::and(&mut self.cx, succeeds);
            for (ranges, effects) in
                [(&precompile_ranges, succeeds), (&stateful_precompile_ranges, unchanged)]
            {
                let outside = outside_ranges(&mut self.cx, &target, ranges);
                let applies = SymBoolExpr::and(&mut self.cx, vec![no_code.clone(), outside]);
                let not_applies = applies.not(&mut self.cx);
                axioms.push(SymBoolExpr::or(&mut self.cx, vec![not_applies, effects]));
            }
        }
        Ok(axioms)
    }

    /// Returns constraints encoding that unknown accounts have the same code, nonces and balances
    /// after calls of A and B that left them in the same state.
    fn unknown_account_axioms(
        &mut self,
        constraints: &[SymBoolExpr],
        state_a: &PathState,
        state_b: &PathState,
    ) -> Vec<SymBoolExpr> {
        let mut pairs = Vec::new();
        for a in state_a.unknown_calls.iter().filter_map(|call| call.world_after.as_ref()) {
            for b in state_b.unknown_calls.iter().filter_map(|call| call.world_after.as_ref()) {
                if a != b {
                    pairs.push((a, b));
                }
            }
        }
        if pairs.is_empty() {
            return Vec::new();
        }
        let mut path_vars = SymbolicVars::default();
        for constraint in constraints {
            constraint.collect_vars(&mut path_vars);
        }
        let accounts =
            union(state_a.world.symbolic_code_accounts(), state_b.world.symbolic_code_accounts());
        let cx = &mut self.cx;
        let mut axioms = Vec::new();
        for (a, b) in pairs {
            let mut same = Vec::new();
            for (_, account) in &accounts {
                for name in ["codesize", "codehash", "nonce", "balance_change"] {
                    let left = SymbolicWorld::unknown_account_symbol(cx, name, *account, a);
                    let right = SymbolicWorld::unknown_account_symbol(cx, name, *account, b);
                    let equal = SymBoolExpr::eq(cx, left, right);
                    let mut vars = SymbolicVars::default();
                    equal.collect_vars(&mut vars);
                    if vars.is_subset(&path_vars) {
                        same.push(equal);
                    }
                }
            }
            if !same.is_empty() {
                let differs = SymBoolExpr::eq(cx, a.clone(), b.clone()).not(cx);
                let same = SymBoolExpr::and(cx, same);
                axioms.push(SymBoolExpr::or(cx, vec![differs, same]));
            }
        }
        axioms
    }

    /// Returns the constraints that make unknown code one fixed function: the n-th call of A and
    /// the n-th call of B with the same inputs get the same answer.
    fn unknown_call_axioms(
        &mut self,
        executor: &ExecutorView<'_>,
        calls_a: &[UnknownCall],
        calls_b: &[UnknownCall],
    ) -> Result<Vec<SymBoolExpr>, SymbolicError> {
        let mut axioms = Vec::new();
        for a in calls_a {
            for b in calls_b {
                if unknown_outputs_identical(a, b) {
                    continue;
                }
                let same_ordinal =
                    SymBoolExpr::eq(&mut self.cx, a.ordinal.clone(), b.ordinal.clone());
                if same_ordinal.as_const() == Some(false) {
                    continue;
                }
                let same_inputs = self.unknown_inputs_equal_parts(
                    executor,
                    &UnknownCallInputs::from_call(a),
                    &UnknownCallInputs::from_call(b),
                )?;
                if same_inputs.as_const() == Some(false) {
                    continue;
                }
                let cx = &mut self.cx;
                let same = SymBoolExpr::and(cx, vec![same_inputs, same_ordinal]);
                // Bytes past the returned length are never read, so the answers may as well
                // agree on them too, which keeps this cheap.
                let mut outputs = vec![
                    SymBoolExpr::eq(cx, a.success.clone(), b.success.clone()),
                    SymBoolExpr::eq(cx, a.output_len.clone(), b.output_len.clone()),
                    words_equal(cx, &a.output, &b.output),
                ];
                if let (Some(left), Some(right)) = (&a.world_after, &b.world_after) {
                    outputs.push(SymBoolExpr::eq(cx, left.clone(), right.clone()));
                }
                if let (Some(left), Some(right)) = (&a.ether_in, &b.ether_in) {
                    outputs.push(SymBoolExpr::eq(cx, left.clone(), right.clone()));
                }
                let outputs = SymBoolExpr::and(cx, outputs);
                if outputs.as_const() == Some(true) {
                    continue;
                }
                let differs = same.not(cx);
                let axiom = SymBoolExpr::or(cx, vec![differs, outputs]);
                if axiom.as_const() != Some(true) {
                    axioms.push(axiom);
                }
            }
        }
        Ok(axioms)
    }

    /// Returns how many calls in `earlier_calls` had the same inputs as `inputs`.
    fn unknown_call_ordinal(
        &mut self,
        executor: &ExecutorView<'_>,
        earlier_calls: &[UnknownCall],
        inputs: &UnknownCallInputs<'_>,
    ) -> Result<SymExpr, SymbolicError> {
        let mut ordinal = SymExpr::zero(&mut self.cx);
        for earlier in earlier_calls {
            let same = self.unknown_inputs_equal_parts(
                executor,
                &UnknownCallInputs::from_call(earlier),
                inputs,
            )?;
            if same.as_const() == Some(false) {
                continue;
            }
            let cx = &mut self.cx;
            let one = SymExpr::one(cx);
            let zero = SymExpr::zero(cx);
            let count = SymExpr::ite(cx, same, one, zero);
            ordinal = SymExpr::binop(cx, SymBinOp::Add, ordinal, count);
        }
        Ok(ordinal)
    }

    /// Returns the condition under which two calls into unknown code have the same inputs,
    /// including the state of the accounts that the programs changed, which the callee may read.
    fn unknown_inputs_equal_parts(
        &mut self,
        executor: &ExecutorView<'_>,
        a: &UnknownCallInputs<'_>,
        b: &UnknownCallInputs<'_>,
    ) -> Result<SymBoolExpr, SymbolicError> {
        if a.opcode != b.opcode
            || a.caller != b.caller
            || a.gas_limit.is_some() != b.gas_limit.is_some()
        {
            return Ok(SymBoolExpr::constant(&mut self.cx, false));
        }
        let mut same = Vec::new();
        for (left, right) in [
            (a.world, b.world),
            (a.target, b.target),
            (a.value, b.value),
            (a.input_len, b.input_len),
        ]
        .into_iter()
        .chain(a.gas_limit.zip(b.gas_limit))
        {
            let eq = SymBoolExpr::eq(&mut self.cx, left.clone(), right.clone());
            if eq.as_const() == Some(false) {
                return Ok(eq);
            }
            same.push(eq);
        }
        let same_bytes =
            bytes_mismatch(&mut self.cx, (a.input_len, a.input), (b.input_len, b.input))
                .not(&mut self.cx);
        if same_bytes.as_const() == Some(false) {
            return Ok(same_bytes);
        }
        same.push(same_bytes);
        let mut world_a = a.caller_world.clone();
        let mut world_b = b.caller_world.clone();
        let differs = self.world_mismatch(executor, &mut world_a, &mut world_b)?;
        same.push(differs.not(&mut self.cx));
        Ok(SymBoolExpr::and(&mut self.cx, same))
    }

    fn materialize_equivalence(
        &mut self,
        input: &SymbolicEquivalenceInput<'_>,
        env: &EquivalenceEnv,
        calldata: &SymbolicCalldata,
        (state_a, state_b): (&PathState, &PathState),
        constraints: &[SymBoolExpr],
        unknown_calls: usize,
    ) -> Result<SymbolicEquivalenceCounterexample, SymbolicError> {
        let reads_origin = state_a.reads_origin || state_b.reads_origin;
        // Prefer a model with `caller == origin`, which replay can reproduce faithfully.
        let same_origin = SymBoolExpr::eq(&mut self.cx, env.caller.clone(), env.origin.clone());
        let with_same_origin = (reads_origin && same_origin.as_const() != Some(false))
            .then(|| [constraints, &[same_origin]].concat())
            .filter(|with| matches!(self.is_sat_with_state(state_b, with), Ok(true)));
        let model_constraints = with_same_origin.as_deref().unwrap_or(constraints);
        let replayable_storage = state_b.world.replay_storage_symbols();
        let model = self.solver.model_with_replayable_storage(
            &mut self.cx,
            model_constraints,
            &replayable_storage,
        )?;
        let calldata_bytes = Bytes::from(calldata.model_to_bytes(&mut self.cx, &model)?);
        let args = match input.function {
            Some(_) => calldata.model_to_args(&mut self.cx, &model)?,
            None => Vec::new(),
        };
        // Replay starts from empty storage, so a slot that the model leaves open holds zero, which
        // the key of another slot may depend on.
        for symbol in replayable_storage {
            self.cx.mark_replayable_input(symbol);
        }
        let storage = state_b.world.replay_storage_assignments(&self.cx, &model, false)?;
        let word = |expr: &SymExpr| -> Result<U256, SymbolicError> {
            Ok(expr.eval_model_if_complete(&model)?.unwrap_or_default())
        };
        let address =
            |expr: &SymExpr| -> Result<Address, SymbolicError> { Ok(word_to_address(word(expr)?)) };
        let env_address = address(&env.address)?;
        let caller = address(&env.caller)?;
        let origin = address(&env.origin)?;
        // Of the words that name one account, the first has its balance. Side B's list starts with
        // the reads of side A.
        let mut balances = Vec::<(Address, U256)>::new();
        for (addr_expr, balance) in
            union(state_b.world.initial_balances(), state_a.world.initial_balances())
        {
            let concrete = address(&addr_expr)?;
            if !balances.iter().any(|(known, _)| *known == concrete) {
                balances.push((concrete, word(&balance)?));
            }
        }

        // Cap placeholder allocations on pre-Spurious Dragon forks where runtime code size is
        // unbounded so an arbitrarily large solver witness cannot OOM concrete replay.
        const MAX_UNBOUNDED_REPLAY_CODE_SIZE: usize = 64 * 1024;
        let max_code_size =
            input.executor.max_symbolic_code_size().unwrap_or(MAX_UNBOUNDED_REPLAY_CODE_SIZE);
        let mut world_check = state_b.world.clone();
        let mut seen_code_accounts = HashSet::<Address>::default();
        let mut code = Vec::new();
        let mut nonces = Vec::new();
        let mut unknown_codehash = false;
        for (addr_expr, raw_account) in
            union(state_a.world.symbolic_code_accounts(), state_b.world.symbolic_code_accounts())
        {
            let concrete = address(&addr_expr)?;
            if concrete == env_address
                || !world_check.is_unknown_account(&mut self.cx, &input.executor, concrete)?
            {
                continue;
            }
            if !seen_code_accounts.insert(concrete) {
                continue;
            }
            let codesize = SymExpr::var(&mut self.cx, &format!("codesize_{raw_account:?}"));
            let size =
                usize::try_from(word(&codesize)?).unwrap_or(max_code_size).min(max_code_size);
            if size > 0 {
                // The model only lets `tx.origin` hold an EIP-7702 designator; anything else is
                // rejected by replay.
                let designator = concrete == origin
                    && input.executor.spec_id >= SpecId::PRAGUE
                    && size == EIP7702_BYTECODE_LEN;
                debug_assert!(
                    concrete != origin || designator,
                    "invalid tx.origin code size {size}"
                );
                let placeholder = if designator {
                    Bytecode::new_eip7702(Address::ZERO).original_bytes()
                } else {
                    Bytes::from(vec![0u8; size])
                };
                if state_a.world.has_symbolic_codehash(raw_account)
                    || state_b.world.has_symbolic_codehash(raw_account)
                {
                    let codehash = SymExpr::var(&mut self.cx, &format!("codehash_{raw_account:?}"));
                    let modeled = word(&codehash)?;
                    let actual = U256::from_be_bytes(keccak256(&placeholder).0);
                    if modeled != actual {
                        unknown_codehash = true;
                    }
                }
                code.push((concrete, placeholder));
            } else {
                let nonce = SymExpr::var(&mut self.cx, &format!("nonce_{raw_account:?}"));
                let nonce = u64::try_from(word(&nonce)?).unwrap_or(u64::MAX);
                let pre_nonce = if concrete == caller { nonce.saturating_sub(1) } else { nonce };
                if pre_nonce > 0 {
                    nonces.push((concrete, pre_nonce));
                }
            }
        }
        code.sort_unstable_by_key(|(account, _)| *account);
        nonces.sort_unstable_by_key(|(account, _)| *account);

        let env = SymbolicEquivalenceEnv {
            address: env_address,
            caller,
            origin,
            value: word(&env.value)?,
            timestamp: word(&env.timestamp)?,
            number: word(&env.number)?,
            prevrandao: word(&env.prevrandao)?,
            gas_limit: word(&env.gas_limit)?,
            basefee: word(&env.basefee)?,
            blob_basefee: word(&env.blob_basefee)?,
            chain_id: word(&env.chain_id)?,
            slot_num: word(&env.slot_num)?,
            coinbase: address(&env.coinbase)?,
            gas_price: word(&env.gas_price)?,
            balances,
            code,
            nonces,
        };
        Ok(SymbolicEquivalenceCounterexample {
            calldata: calldata_bytes,
            args,
            storage,
            env,
            unknown_calls,
            reads_origin,
            unknown_codehash,
        })
    }
}

struct UnknownCallInputs<'a> {
    opcode: u8,
    caller: Address,
    world: &'a SymExpr,
    target: &'a SymExpr,
    value: &'a SymExpr,
    gas_limit: Option<&'a SymExpr>,
    input_len: &'a SymExpr,
    input: &'a SymBytes,
    caller_world: &'a SymbolicWorld,
}

impl<'a> UnknownCallInputs<'a> {
    const fn from_call(call: &'a UnknownCall) -> Self {
        Self {
            opcode: call.opcode,
            caller: call.caller,
            world: &call.world,
            target: &call.target,
            value: &call.value,
            gas_limit: call.gas_limit.as_ref(),
            input_len: &call.input_len,
            input: &call.input,
            caller_world: &call.caller_world,
        }
    }
}

fn unknown_outputs_identical(a: &UnknownCall, b: &UnknownCall) -> bool {
    a.success == b.success
        && a.output_len == b.output_len
        && a.output == b.output
        && a.world_after == b.world_after
        && a.ether_in == b.ether_in
}

/// Appends the items of `right` missing from `left`, keeping first-seen order.
fn union<T: PartialEq>(mut left: Vec<T>, right: Vec<T>) -> Vec<T> {
    for item in right {
        if !left.contains(&item) {
            left.push(item);
        }
    }
    left
}

/// Returns the condition under which two logs differ.
fn log_mismatch(cx: &mut SymCx, log_a: &SymbolicLog, log_b: &SymbolicLog) -> SymBoolExpr {
    let (topics_a, len_a, data_a, emitter_a) = log_a.clone().into_parts();
    let (topics_b, len_b, data_b, emitter_b) = log_b.clone().into_parts();
    if topics_a.len() != topics_b.len() {
        return SymBoolExpr::constant(cx, true);
    }
    let mut diffs = vec![
        SymBoolExpr::eq(cx, emitter_a, emitter_b).not(cx),
        bytes_mismatch(cx, (&len_a, &data_a), (&len_b, &data_b)),
    ];
    // Unknown code may emit logs too, so calls into it before or after a log differ.
    if let (Some(left), Some(right)) = (&log_a.unknown_world, &log_b.unknown_world) {
        diffs.push(SymBoolExpr::eq(cx, left.clone(), right.clone()).not(cx));
    }
    for (topic_a, topic_b) in topics_a.iter().zip(topics_b.iter()) {
        diffs.push(SymBoolExpr::eq(cx, topic_a.clone(), topic_b.clone()).not(cx));
    }
    SymBoolExpr::or(cx, diffs)
}

/// Returns the condition under which two byte buffers differ in length or in a byte in range.
fn bytes_mismatch(
    cx: &mut SymCx,
    (len_a, a): (&SymExpr, &SymBytes),
    (len_b, b): (&SymExpr, &SymBytes),
) -> SymBoolExpr {
    if len_a == len_b && a == b {
        return SymBoolExpr::constant(cx, false);
    }
    if let (Some(la), Some(lb)) = (len_a.as_const(), len_b.as_const()) {
        if la != lb {
            return SymBoolExpr::constant(cx, true);
        }
        if let Ok(len) = usize::try_from(la) {
            return concrete_len_bytes_mismatch(cx, len, a, b);
        }
    }
    let mut diffs = vec![SymBoolExpr::eq(cx, len_a.clone(), len_b.clone()).not(cx)];
    for idx in 0..a.len().max(b.len()) {
        let left = a.byte(cx, idx);
        let right = b.byte(cx, idx);
        let differ = SymBoolExpr::eq(cx, left, right).not(cx);
        if differ.as_const() == Some(false) {
            continue;
        }
        let in_range = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ugt, len_a, U256::from(idx));
        diffs.push(SymBoolExpr::and(cx, vec![in_range, differ]));
    }
    SymBoolExpr::or(cx, diffs)
}

/// Compares `len` bytes of `a` and `b` using word-sized chunks wherever both buffers expose word
/// fragments (including 4-byte selector prefixes followed by 32-byte ABI words).
fn concrete_len_bytes_mismatch(
    cx: &mut SymCx,
    len: usize,
    a: &SymBytes,
    b: &SymBytes,
) -> SymBoolExpr {
    let max_cap = a.len().max(b.len());
    let limit = len.min(max_cap);
    if limit == 0 {
        return SymBoolExpr::constant(cx, false);
    }
    let mut diffs = Vec::new();
    let mut offset = if limit >= 4 && len % 32 == 4 {
        push_chunk_mismatch(cx, a, b, 0, 4, &mut diffs);
        4
    } else {
        0
    };
    while offset < limit {
        let chunk = (limit - offset).min(32);
        push_chunk_mismatch(cx, a, b, offset, chunk, &mut diffs);
        offset += chunk;
    }
    SymBoolExpr::or(cx, diffs)
}

fn push_chunk_mismatch(
    cx: &mut SymCx,
    a: &SymBytes,
    b: &SymBytes,
    offset: usize,
    chunk: usize,
    diffs: &mut Vec<SymBoolExpr>,
) {
    if let (Some(left), Some(right)) =
        (a.try_word_fragment_at(cx, offset, chunk), b.try_word_fragment_at(cx, offset, chunk))
    {
        let differ = SymBoolExpr::eq(cx, left, right).not(cx);
        if differ.as_const() != Some(false) {
            diffs.push(differ);
        }
        return;
    }
    for idx in offset..offset + chunk {
        let left = a.byte(cx, idx);
        let right = b.byte(cx, idx);
        let differ = SymBoolExpr::eq(cx, left, right).not(cx);
        if differ.as_const() != Some(false) {
            diffs.push(differ);
        }
    }
}

/// Returns the condition under which the words two buffers were cut from are all equal, which
/// implies equal bytes in range and stays cheap for word-built buffers.
fn words_equal(cx: &mut SymCx, a: &SymBytes, b: &SymBytes) -> SymBoolExpr {
    let (a, b) = (a.without_size(), b.without_size());
    let mut same = Vec::new();
    for start in (0..a.len().max(b.len())).step_by(32) {
        let left = a.word_at(cx, start);
        let right = b.word_at(cx, start);
        if left != right {
            same.push(SymBoolExpr::eq(cx, left, right));
        }
    }
    SymBoolExpr::and(cx, same)
}

/// Returns the addresses that may hold a precompile: those of the hardfork and the configured
/// network, and `P256VERIFY`, which BSC has before Osaka, as the chain ID is symbolic.
fn possible_precompile_addresses(executor: &ExecutorView<'_>) -> Vec<Address> {
    let mut addresses = executor.precompile_addresses.clone();
    addresses.extend_from_slice(&executor.network_precompiles);
    addresses.push(P256VERIFY_ADDRESS);
    addresses
}

/// Coalesces addresses into inclusive `[lo, hi]` word ranges.
fn address_ranges(mut addresses: Vec<Address>) -> Vec<(U256, U256)> {
    addresses.sort_unstable();
    addresses.dedup();
    let mut ranges = Vec::<(U256, U256)>::new();
    for word in addresses.into_iter().map(address_word) {
        if let Some((_, hi)) = ranges.last_mut()
            && *hi + U256::ONE == word
        {
            *hi = word;
        } else {
            ranges.push((word, word));
        }
    }
    ranges
}

/// Returns the condition under which `word` is in none of the inclusive `ranges`.
fn outside_ranges(cx: &mut SymCx, word: &SymExpr, ranges: &[(U256, U256)]) -> SymBoolExpr {
    let mut outside = Vec::with_capacity(ranges.len());
    for &(lo, hi) in ranges {
        outside.push(if lo == hi {
            SymBoolExpr::eq_word_const(cx, word, lo).not(cx)
        } else {
            let below = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, word, lo);
            let above = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ugt, word, hi);
            SymBoolExpr::or(cx, vec![below, above])
        });
    }
    SymBoolExpr::and(cx, outside)
}
