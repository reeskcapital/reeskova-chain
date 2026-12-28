//! Cambios pendientes de una transacción de contrato.
//!
//! Nada toca la base durante la ejecución. Las escrituras quedan aquí y al
//! final se convierten en operaciones de `rsc-state`. Un submensaje fallido
//! vuelve a una copia anterior del overlay, así que sus efectos desaparecen
//! sin dejar rastro.

use rsc_crypto::KeyId;
use rsc_state::{derive_account_id, AccountId, State, StateError, StateOperation};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

/// Por qué no se pudo mover saldo. Lo decide el estado, así que es igual en
/// todos los nodos.
#[derive(Debug)]
pub(crate) enum MoveError {
    /// Alguna de las dos cuentas no existe.
    AccountNotFound,
    /// El que paga no tiene saldo.
    InsufficientFunds,
    /// Error de lectura del estado. No es culpa del contrato.
    State(StateError),
}

impl From<StateError> for MoveError {
    fn from(err: StateError) -> Self {
        MoveError::State(err)
    }
}

#[derive(Clone)]
pub(crate) struct Overlay {
    sender: AccountId,
    reserved: u128,
    balances: BTreeMap<AccountId, u128>,
    created: BTreeSet<AccountId>,
    journal: Vec<StateOperation>,
    data: BTreeMap<[u8; 32], BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
}

impl Overlay {
    /// `reserved` es la comisión máxima del emisor. Queda fuera de su saldo
    /// visible, así que el contrato nunca gasta lo que luego se cobra.
    pub(crate) fn new(sender: AccountId, reserved: u128) -> Self {
        Self {
            sender,
            reserved,
            balances: BTreeMap::new(),
            created: BTreeSet::new(),
            journal: Vec::new(),
            data: BTreeMap::new(),
        }
    }

    /// Saldo visible. `None` si la cuenta no existe.
    pub(crate) fn balance(
        &self,
        state: &State,
        account: &AccountId,
    ) -> Result<Option<u128>, StateError> {
        if let Some(balance) = self.balances.get(account) {
            return Ok(Some(*balance));
        }
        Ok(state.get_account(account)?.map(|found| {
            let balance = found.native_balance();
            if *account == self.sender {
                balance.saturating_sub(self.reserved)
            } else {
                balance
            }
        }))
    }

    /// Mueve `amount` de `from` a `to`. Cero o la misma cuenta no hacen nada.
    pub(crate) fn move_native(
        &mut self,
        state: &State,
        from: AccountId,
        to: AccountId,
        amount: u128,
    ) -> Result<(), MoveError> {
        let from_balance = self.balance(state, &from)?.ok_or(MoveError::AccountNotFound)?;
        let to_balance = self.balance(state, &to)?.ok_or(MoveError::AccountNotFound)?;
        if amount == 0 || from == to {
            return Ok(());
        }
        let from_after = from_balance
            .checked_sub(amount)
            .ok_or(MoveError::InsufficientFunds)?;
        let to_after = to_balance
            .checked_add(amount)
            .ok_or(MoveError::InsufficientFunds)?;
        self.balances.insert(from, from_after);
        self.balances.insert(to, to_after);
        self.journal
            .push(StateOperation::MoveNative { from, to, amount });
        Ok(())
    }

    /// Crea la cuenta de `owner` con saldo cero. Falla si ya existe.
    pub(crate) fn create_account(
        &mut self,
        state: &State,
        owner: KeyId,
    ) -> Result<Option<AccountId>, StateError> {
        let id = derive_account_id(&owner);
        if self.created.contains(&id) || state.account_exists(&id)? {
            return Ok(None);
        }
        self.created.insert(id);
        self.balances.insert(id, 0);
        self.journal.push(StateOperation::CreateAccount {
            owner_key_id: owner,
        });
        Ok(Some(id))
    }

    pub(crate) fn get(
        &self,
        state: &State,
        space: &[u8; 32],
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StateError> {
        if let Some(pending) = self.data.get(space).and_then(|map| map.get(key)) {
            return Ok(pending.clone());
        }
        state.get_data(space, key)
    }

    pub(crate) fn set(&mut self, space: [u8; 32], key: Vec<u8>, value: Vec<u8>) {
        self.data.entry(space).or_default().insert(key, Some(value));
    }

    pub(crate) fn remove(&mut self, space: [u8; 32], key: Vec<u8>) {
        self.data.entry(space).or_default().insert(key, None);
    }

    /// Siguiente registro vivo de `space` en `[lower, upper)`.
    ///
    /// `after` es la última clave devuelta; el cursor avanza estrictamente.
    /// Devuelve también cuántas claves borradas tuvo que saltar, para cobrarlas.
    pub(crate) fn next(
        &self,
        state: &State,
        space: &[u8; 32],
        lower: Option<&[u8]>,
        upper: Option<&[u8]>,
        after: Option<&[u8]>,
        reverse: bool,
    ) -> Result<(Option<(Vec<u8>, Vec<u8>)>, u64), StateError> {
        let pending = self.data.get(space);
        let mut cursor: Option<Vec<u8>> = after.map(<[u8]>::to_vec);
        let mut skipped = 0u64;
        loop {
            let (low, high) = window(lower, upper, cursor.as_deref(), reverse);
            if is_empty(low, high) {
                return Ok((None, skipped));
            }
            let stored = state.seek_data(space, low, high, reverse)?;
            let overlay = pending.and_then(|map| {
                let mut range = map.range::<[u8], _>((low, high));
                if reverse {
                    range.next_back()
                } else {
                    range.next()
                }
            });
            let take_overlay = match (&stored, &overlay) {
                (None, None) => return Ok((None, skipped)),
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (Some((stored_key, _)), Some((overlay_key, _))) => {
                    if reverse {
                        overlay_key.as_slice() >= stored_key.as_slice()
                    } else {
                        overlay_key.as_slice() <= stored_key.as_slice()
                    }
                }
            };
            if !take_overlay {
                return Ok((stored, skipped));
            }
            let (key, value) = overlay.expect("overlay candidate");
            match value {
                Some(value) => return Ok((Some((key.clone(), value.clone())), skipped)),
                None => {
                    skipped += 1;
                    cursor = Some(key.clone());
                }
            }
        }
    }

    /// Operaciones finales: cuentas y saldos en el orden en que ocurrieron,
    /// luego los datos ordenados por espacio y clave.
    pub(crate) fn into_operations(self) -> Vec<StateOperation> {
        let mut operations = self.journal;
        for (space, records) in self.data {
            for (key, value) in records {
                operations.push(StateOperation::PutData { space, key, value });
            }
        }
        operations
    }
}

/// `BTreeMap::range` entra en pánico con un rango invertido; se corta antes.
fn is_empty(low: Bound<&[u8]>, high: Bound<&[u8]>) -> bool {
    match (low, high) {
        (Bound::Included(a), Bound::Included(b)) => a > b,
        (Bound::Included(a) | Bound::Excluded(a), Bound::Excluded(b))
        | (Bound::Excluded(a), Bound::Included(b)) => a >= b,
        _ => false,
    }
}

fn window<'a>(
    lower: Option<&'a [u8]>,
    upper: Option<&'a [u8]>,
    cursor: Option<&'a [u8]>,
    reverse: bool,
) -> (Bound<&'a [u8]>, Bound<&'a [u8]>) {
    let low = lower.map_or(Bound::Unbounded, Bound::Included);
    let high = upper.map_or(Bound::Unbounded, Bound::Excluded);
    match (cursor, reverse) {
        (None, _) => (low, high),
        (Some(cursor), false) => (Bound::Excluded(cursor), high),
        (Some(cursor), true) => (low, Bound::Excluded(cursor)),
    }
}
