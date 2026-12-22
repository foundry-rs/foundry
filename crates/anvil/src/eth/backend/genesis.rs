//! Genesis settings

use crate::eth::backend::db::{AccountInfo, Bytecode, DatabaseResult, Db};
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{Address, B256, KECCAK256_EMPTY, U256};

/// Genesis settings
#[derive(Clone, Debug, Default)]
pub struct GenesisConfig {
    /// The initial number for the genesis block
    pub number: u64,
    /// The initial timestamp for the genesis block
    pub timestamp: u64,
    /// Balance for genesis accounts
    pub balance: U256,
    /// All accounts that should be initialised at genesis
    pub accounts: Vec<Address>,
    /// The `genesis.json` if provided
    pub genesis_init: Option<Genesis>,
}

impl GenesisConfig {
    /// Returns fresh `AccountInfo`s for the configured `accounts`
    pub fn account_infos(&self) -> impl Iterator<Item = (Address, AccountInfo)> + '_ {
        self.accounts.iter().copied().map(|address| {
            // The default account carries empty code, so `code_by_hash` doesn't get called.
            let info = AccountInfo::default().with_balance(self.balance);
            (address, info)
        })
    }

    /// If an initial `genesis.json` was provided, this applies the account alloc to the db
    pub fn apply_genesis_json_alloc(&self, db: &mut dyn Db) -> DatabaseResult<()> {
        if let Some(ref genesis) = self.genesis_init {
            for (addr, mut acc) in genesis.alloc.clone() {
                let storage = std::mem::take(&mut acc.storage);
                // insert all accounts
                db.insert_account(addr, self.genesis_to_account_info(&acc));
                // insert all storage values
                for (k, v) in &storage.unwrap_or_default() {
                    db.set_storage_at(addr, *k, *v)?;
                }
            }
        }
        Ok(())
    }

    /// Returns whether the `genesis.json` alloc sets storage `slot` of `address`.
    pub fn allocates_storage(&self, address: Address, slot: U256) -> bool {
        self.genesis_init
            .as_ref()
            .and_then(|genesis| genesis.alloc.get(&address)?.storage.as_ref())
            .is_some_and(|storage| storage.contains_key(&B256::from(slot)))
    }

    /// Converts a [`GenesisAccount`] to an [`AccountInfo`]
    fn genesis_to_account_info(&self, acc: &GenesisAccount) -> AccountInfo {
        let GenesisAccount { code, balance, nonce, .. } = acc.clone();
        let code = code.map(Bytecode::from_stored);
        AccountInfo::new(
            balance,
            nonce.unwrap_or_default(),
            code.as_ref().map(|code| code.hash_slow()).unwrap_or(KECCAK256_EMPTY),
            code,
        )
    }
}
