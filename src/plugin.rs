use std::{collections::HashMap, str::FromStr, sync::Mutex};

use agave_geyser_plugin_interface::geyser_plugin_interface::{
    GeyserPlugin, ReplicaAccountInfoVersions,
};
use dashmap::DashMap;
use smallvec::SmallVec;
use solana_account::{AccountSharedData, ReadableAccount, WritableAccount};
use solana_hash::Hash;
use solana_lattice_hash::lt_hash::{self, LtHash};
use solana_pubkey::Pubkey;

#[derive(Debug)]
struct LatticePlugin {
    lt_hash: Mutex<LtHash>,
    accounts_at_slot: DashMap<u64, HashMap<Pubkey, (u64, AccountSharedData)>>,
    confirmed_accounts: DashMap<Pubkey, AccountSharedData>,
}

pub const HASH_BYTES: usize = 32;
pub const ZERO_LAMPORT_ACCOUNT_HASH: Hash = Hash::new_from_array([0; HASH_BYTES]);

impl LatticePlugin {
    fn update_lattice_with_confirmed_accounts(
        &self,
        accounts: Vec<(Pubkey, AccountSharedData)>,
    ) -> LtHash {
        let mut delta_hash = LtHash::identity();
        for (pubkey, account) in accounts {
            let lt_hash = Self::lt_hash_account(&account, &pubkey);
            {
                if let Some(existing_account) = self.confirmed_accounts.get(&pubkey) {
                    let existing_account = existing_account.value();
                    let existing_lt_hash = Self::lt_hash_account(existing_account, &pubkey);
                    delta_hash.mix_out(&existing_lt_hash);
                    self.lt_hash.lock().unwrap().mix_out(&existing_lt_hash);
                };
            }
            self.confirmed_accounts.insert(pubkey, account);
            self.lt_hash.lock().unwrap().mix_in(&lt_hash);
            delta_hash.mix_in(&lt_hash);
        }
        delta_hash
    }

    fn add_account_to_slot(
        &self,
        slot: u64,
        write_version: u64,
        pubkey: Pubkey,
        account: AccountSharedData,
    ) {
        self.accounts_at_slot
            .entry(slot)
            .and_modify(|accounts| {
                accounts
                    .entry(pubkey)
                    .and_modify(|(current_write_version, current_account)| {
                        if write_version < *current_write_version {
                            *current_write_version = write_version;
                            *current_account = account.clone();
                        }
                    })
                    .or_insert((write_version, account.clone()));
            })
            .or_insert_with(|| HashMap::from_iter(vec![(pubkey, (write_version, account))]));
    }

    fn remove_accounts_at_slot(&self, slot: u64) -> Option<Vec<(Pubkey, AccountSharedData)>> {
        self.accounts_at_slot.remove(&slot).map(|(_, accounts)| {
            accounts
                .into_iter()
                .map(|(pubkey, (_, account))| (pubkey, account))
                .collect()
        })
    }

    pub fn lt_hash_account(account: &impl ReadableAccount, pubkey: &Pubkey) -> LtHash {
        if account.lamports() == 0 {
            return LtHash::identity();
        }

        let hasher = Self::hash_account_helper(account, pubkey);
        let lt_hash = LtHash::with(&hasher);
        lt_hash
    }
    /// Hashes `account` and returns the underlying Hasher
    pub fn hash_account_helper(account: &impl ReadableAccount, pubkey: &Pubkey) -> blake3::Hasher {
        let mut hasher = blake3::Hasher::new();

        // allocate a buffer on the stack that's big enough
        // to hold a token account or a stake account
        const META_SIZE: usize = 8 /* lamports */ + 8 /* rent_epoch */ + 1 /* executable */ + 32 /* owner */ + 32 /* pubkey */;
        const DATA_SIZE: usize = 200; // stake accounts are 200 B and token accounts are 165-182ish B
        const BUFFER_SIZE: usize = META_SIZE + DATA_SIZE;
        let mut buffer = SmallVec::<[u8; BUFFER_SIZE]>::new();

        // collect lamports, rent_epoch into buffer to hash
        buffer.extend_from_slice(&account.lamports().to_le_bytes());
        buffer.extend_from_slice(&account.rent_epoch().to_le_bytes());

        let data = account.data();
        if data.len() > DATA_SIZE {
            // For larger accounts whose data can't fit into the buffer, update the hash now.
            hasher.update(&buffer);
            buffer.clear();

            // hash account's data
            hasher.update(data);
        } else {
            // For small accounts whose data can fit into the buffer, append it to the buffer.
            buffer.extend_from_slice(data);
        }

        // collect exec_flag, owner, pubkey into buffer to hash
        buffer.push(account.executable().into());
        buffer.extend_from_slice(account.owner().as_ref());
        buffer.extend_from_slice(pubkey.as_ref());
        hasher.update(&buffer);

        hasher
    }
}

impl GeyserPlugin for LatticePlugin {
    fn name(&self) -> &'static str {
        "LatticePlugin"
    }

    fn on_load(
        &mut self,
        _config_file: &str,
        _is_reload: bool,
    ) -> agave_geyser_plugin_interface::geyser_plugin_interface::Result<()> {
        solana_logger::setup_with_default("info");
        Ok(())
    }

    fn update_account(
        &self,
        account: ReplicaAccountInfoVersions,
        slot: u64,
        is_startup: bool,
    ) -> agave_geyser_plugin_interface::geyser_plugin_interface::Result<()> {
        let ReplicaAccountInfoVersions::V0_0_3(account) = account else {
            log::error!("Received update_account for non-v0.0.3 account");
            return Ok(());
        };
        let pubkey = account.pubkey.try_into().unwrap();
        let account_shared_data = AccountSharedData::create(
            account.lamports,
            account.data.to_vec(),
            account.owner.try_into().unwrap(),
            account.executable,
            account.rent_epoch,
        );
        if !is_startup {
            self.add_account_to_slot(slot, account.write_version, pubkey, account_shared_data);
        } else {
            self.update_lattice_with_confirmed_accounts(vec![(pubkey, account_shared_data)]);
        }
        Ok(())
    }

    fn update_slot_status(
        &self,
        slot: u64,
        parent: Option<u64>,
        status: &agave_geyser_plugin_interface::geyser_plugin_interface::SlotStatus,
    ) -> agave_geyser_plugin_interface::geyser_plugin_interface::Result<()> {
        if status == &agave_geyser_plugin_interface::geyser_plugin_interface::SlotStatus::Confirmed
        {
            if let Some(accounts) = self.remove_accounts_at_slot(slot) {
                let delta_hash = self.update_lattice_with_confirmed_accounts(accounts);
                let mut brute_force_hash = LtHash::identity();
                for value in self.confirmed_accounts.iter() {
                    let pubkey = value.key();
                    let account = value.value();
                    brute_force_hash.mix_in(&Self::lt_hash_account(account, pubkey));
                }
                log::info!(
                    "accounts_lt_hash at slot {}: delta_hash: {:?} checksum: {:?} brute_force_checksum: {:?}",
                    slot,
                    delta_hash.checksum().to_string(),
                    self.lt_hash.lock().unwrap().checksum().to_string(),
                    brute_force_hash.checksum().to_string()
                );
            }
        }
        Ok(())
    }
}

impl Default for LatticePlugin {
    fn default() -> Self {
        LatticePlugin {
            accounts_at_slot: DashMap::new(),
            confirmed_accounts: DashMap::new(),
            lt_hash: Mutex::new(LtHash::identity()),
        }
    }
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
/// # Safety
///
/// This function returns the Plugin pointer as trait GeyserPlugin.
pub unsafe extern "C" fn _create_plugin() -> *mut dyn GeyserPlugin {
    let plugin = LatticePlugin::default();
    let plugin: Box<dyn GeyserPlugin> = Box::new(plugin);
    Box::into_raw(plugin)
}
