//! Tests for Tempo nodes started from a custom genesis.

use super::*;
use tempo_precompiles::{
    account_keychain::AccountKeychain,
    tip20::{ISSUER_ROLE, ITIP20},
};

/// A genesis that already has fee tokens with their own issuer starts with funded dev accounts,
/// keeping the state it allocates.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_genesis_with_own_token_issuer() {
    let config = NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()));
    let accounts = config.genesis_accounts.iter().map(|wallet| wallet.address());
    let [issuer, allocated, sender] = accounts.take(3).collect::<Vec<_>>().try_into().unwrap();
    let allocated_balance = U256::from(7);
    let liquidity = U256::from(10u64.pow(10));

    let mut alloc = BTreeMap::<Address, BTreeMap<U256, U256>>::new();
    for (address, quote_token) in [(PATH_USD, Address::ZERO), (ALPHA_USD, PATH_USD)] {
        let token = TIP20Token::from_address_unchecked(address);
        alloc.entry(address).or_default().extend([
            (token.roles[issuer][ISSUER_ROLE].slot(), U256::ONE),
            // The short string "USD".
            (token.currency.base_slot(), U256::from_be_slice(b"USD") << 232 | U256::from(6)),
            (token.quote_token.slot(), quote_token.into_word().into()),
            (token.transfer_policy_id.slot(), U256::from(ALLOW_ALL_POLICY_ID) << 160),
            (token.supply_cap.slot(), U256::from(u128::MAX)),
            (token.total_supply.slot(), allocated_balance * U256::from(2)),
            (token.balances[allocated].slot(), allocated_balance),
            (token.balances[TEMPO_ADMIN].slot(), allocated_balance),
        ]);
    }
    let fee_manager = TipFeeManager::new();
    let pool = fee_manager.pools[fee_manager.pool_id(ALPHA_USD, PATH_USD)].base_slot();
    let key = AccountKeychain::new().keys[issuer][issuer].base_slot();
    let kept = [
        (TIP_FEE_MANAGER_ADDRESS, pool, liquidity << 128),
        (
            TIP_FEE_MANAGER_ADDRESS,
            fee_manager.user_tokens[sender].slot(),
            ALPHA_USD.into_word().into(),
        ),
        (ACCOUNT_KEYCHAIN_ADDRESS, key, U256::from(u64::MAX) << 8),
    ];
    for (address, slot, value) in kept {
        alloc.entry(address).or_default().insert(slot, value);
    }
    let mut genesis = Genesis::default();
    genesis.alloc.extend(alloc.into_iter().map(|(address, storage)| {
        let storage = storage.into_iter().map(|(slot, value)| (slot.into(), value.into()));
        let account = GenesisAccount::default()
            .with_code(Some(bytes!("ef")))
            .with_storage(Some(storage.collect()));
        (address, account)
    }));

    let (api, handle) = spawn(config.with_genesis(Some(genesis))).await;
    let provider = handle.http_provider();
    for reset in [false, true] {
        if reset {
            api.anvil_reset(None).await.unwrap();
        }
        for (address, slot, value) in kept {
            assert_eq!(provider.get_storage_at(address, slot).await.unwrap(), value, "{address}");
        }
        for token in [PATH_USD, ALPHA_USD] {
            let token = IERC20::new(token, &provider);
            let balance = async |account| token.balanceOf(account).call().await.unwrap();
            assert_eq!(balance(issuer).await, U256::from(u64::MAX));
            assert_eq!(balance(allocated).await, allocated_balance);
            assert_eq!(balance(TEMPO_ADMIN).await, allocated_balance);
        }
        // The pair that the genesis lacks gets liquidity, without spending the admin's balance.
        let pools = IFeeManagerRpc::new(TIP_FEE_MANAGER_ADDRESS, &provider);
        let pool = pools.getPool(PATH_USD, ALPHA_USD).call().await.unwrap();
        assert_eq!(U256::from(pool.reserveValidatorToken), liquidity);

        // The sender pays in AlphaUSD, and the genesis issuer can still mint.
        let recipient = Address::random();
        let mint = ITIP20::mintCall { to: recipient, amount: U256::ONE };
        for tx in [
            TransactionRequest::default().from(sender).to(recipient),
            TransactionRequest::default().from(issuer).to(PATH_USD).with_input(mint.abi_encode()),
        ] {
            let receipt =
                provider.send_transaction(tx.into()).await.unwrap().get_receipt().await.unwrap();
            assert!(receipt.status());
        }
        let alpha = IERC20::new(ALPHA_USD, &provider);
        assert!(alpha.balanceOf(sender).call().await.unwrap() < U256::from(u64::MAX));
    }
}
