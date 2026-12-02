use crate::{
    FullName, FullNameRef, Reference, Target, packed,
    store_impl::{
        file,
        file::{
            Transaction, loose,
            transaction::{Edit, PackedRefs},
        },
    },
    transaction::{Change, LogChange, PreviousValue, RefEdit, RefEditsExt, RefLog},
};

impl Transaction<'_, '_> {
    /// Read the current value of a reference from loose storage, falling back to packed refs.
    ///
    /// Must be called while holding the lock for `name` so the subsequent CAS check
    /// compares against a value that cannot be changed concurrently.
    fn read_existing_ref(
        store: &file::Store,
        name: &FullNameRef,
        packed: Option<&packed::Buffer>,
    ) -> Result<Option<Reference>, Error> {
        store
            .ref_contents(name)
            .map_err(Error::from)
            .and_then(|maybe_loose| {
                maybe_loose
                    .map(|buf| {
                        loose::Reference::try_from_path(name.to_owned(), &buf, store.object_hash)
                            .map(Reference::from)
                            .map_err(Error::from)
                    })
                    .transpose()
            })
            .or_else(|err| match err {
                Error::ReferenceDecode(_) => Ok(None),
                other => Err(other),
            })
            .and_then(|maybe_loose| match (maybe_loose, packed) {
                (None, Some(packed)) => match possibly_adjust_name_for_prefixes(name) {
                    Some(adjusted) => {
                        let storage_name = packed::transaction::storage_name(
                            adjusted,
                            store.precompose_unicode,
                            store.namespace.as_ref(),
                        );
                        packed
                            .try_find_full_name(storage_name.as_ref())
                            .map(|opt| opt.map(Into::into))
                            .map_err(Error::from)
                    }
                    None => Ok(None),
                },
                (None, None) => Ok(None),
                (maybe_loose, _) => Ok(maybe_loose),
            })
    }

    /// Map a lock-acquisition failure to our error type, surfacing genuine I/O errors
    /// (such as a path collision reported as `NotADirectory`) as [`Error::Io`] rather than
    /// burying them in [`Error::LockAcquire`], which is reserved for actual contention.
    // This happens for path collisions where `a` is a ref file, and `a/b` is the lock to be created.
    fn lock_acquire_error(err: gix_lock::acquire::Error, full_name: &str) -> Error {
        match err {
            gix_lock::acquire::Error::Io(err) => Error::Io(err),
            source => Error::LockAcquire {
                source,
                full_name: full_name.into(),
            },
        }
    }

    fn lock_ref_and_apply_change(
        &mut self,
        lock_fail_mode: gix_lock::acquire::Fail,
        change: &mut Edit,
    ) -> Result<(), Error> {
        use std::io::Write;
        let store = self.store;
        let packed = self.packed_transaction.as_ref().and_then(packed::Transaction::buffer);
        let direct_to_packed_refs = matches!(
            self.packed_refs,
            PackedRefs::DeletionsAndNonSymbolicUpdatesRemoveLooseSourceReference(_)
        );
        assert!(
            change.lock.is_none(),
            "locks can only be acquired once and it's all or nothing"
        );

        // Reject Windows reserved device names before acquiring the lock.
        // The lock file itself (e.g. `CON.lock`) is also a device name,
        // so acquiring it would fail or open the device instead of
        // returning the configured validation error.
        store.check_windows_device_name(change.update.name.as_ref())?;

        let lock = match &mut change.update.change {
            Change::Delete { expected, .. } => {
                let (base, relative_path) = store.reference_path_with_base(change.update.name.as_ref());
                let lock = gix_lock::Marker::acquire_to_hold_resource(
                    base.join(relative_path.as_ref()),
                    lock_fail_mode,
                    Some(base.clone().into_owned()),
                )
                .map_err(|err| Self::lock_acquire_error(err, "borrowcheck won't allow change.name()"))?;

                let existing_ref = Self::read_existing_ref(store, change.update.name.as_ref(), packed)?;

                match (&expected, &existing_ref) {
                    (PreviousValue::MustNotExist, _) => {
                        panic!("BUG: MustNotExist constraint makes no sense if references are to be deleted")
                    }
                    (PreviousValue::ExistingMustMatch(_) | PreviousValue::Any, None)
                    | (PreviousValue::MustExist | PreviousValue::Any, Some(_)) => {}
                    (PreviousValue::MustExist | PreviousValue::MustExistAndMatch(_), None) => {
                        return Err(Error::DeleteReferenceMustExist {
                            full_name: change.name(),
                        });
                    }
                    (
                        PreviousValue::MustExistAndMatch(previous) | PreviousValue::ExistingMustMatch(previous),
                        Some(existing),
                    ) => {
                        let actual = existing.target.clone();
                        if *previous != actual {
                            let expected = previous.clone();
                            return Err(Error::ReferenceOutOfDate {
                                full_name: change.name(),
                                expected,
                                actual,
                            });
                        }
                    }
                }

                // Keep the previous value for the caller and ourselves. Maybe they want to keep a log of sorts.
                if let Some(existing) = existing_ref {
                    *expected = PreviousValue::MustExistAndMatch(existing.target);
                }

                Some(lock)
            }
            Change::Update { expected, new, .. } => {
                let (base, relative_path) = store.reference_path_with_base(change.update.name.as_ref());
                let obtain_lock = || {
                    gix_lock::File::acquire_to_update_resource(
                        base.join(relative_path.as_ref()),
                        lock_fail_mode,
                        Some(base.clone().into_owned()),
                    )
                    .map_err(|err| {
                        Self::lock_acquire_error(
                            err,
                            "borrowcheck won't allow change.name() and this will be corrected by caller",
                        )
                    })
                };
                let mut lock = obtain_lock()?;

                let existing_ref = Self::read_existing_ref(store, change.update.name.as_ref(), packed)?;

                match (&expected, &existing_ref) {
                    (PreviousValue::Any, _)
                    | (PreviousValue::MustExist, Some(_))
                    | (PreviousValue::MustNotExist | PreviousValue::ExistingMustMatch(_), None) => {}
                    (PreviousValue::MustExist, None) => {
                        let expected = Target::Object(store.object_hash.null());
                        let full_name = change.name();
                        return Err(Error::MustExist { full_name, expected });
                    }
                    (PreviousValue::MustNotExist, Some(existing)) => {
                        let new = new.clone();
                        return Err(Error::MustNotExist {
                            full_name: change.name(),
                            actual: existing.target.clone(),
                            new,
                        });
                    }
                    (
                        PreviousValue::MustExistAndMatch(previous) | PreviousValue::ExistingMustMatch(previous),
                        Some(existing),
                    ) => {
                        if *previous != existing.target {
                            let actual = existing.target.clone();
                            let expected = previous.to_owned();
                            let full_name = change.name();
                            return Err(Error::ReferenceOutOfDate {
                                full_name,
                                actual,
                                expected,
                            });
                        }
                    }

                    (PreviousValue::MustExistAndMatch(previous), None) => {
                        let expected = previous.to_owned();
                        let full_name = change.name();
                        return Err(Error::MustExist { full_name, expected });
                    }
                }

                fn new_would_change_existing(new: &Target, existing: &Target) -> (bool, bool) {
                    match (new, existing) {
                        (Target::Object(new), Target::Object(old)) => (old != new, false),
                        (Target::Symbolic(new), Target::Symbolic(old)) => (old != new, true),
                        (Target::Object(_), _) => (true, false),
                        (Target::Symbolic(_), _) => (true, true),
                    }
                }

                let (is_effective, is_symbolic) = if let Some(existing) = existing_ref {
                    let (effective, is_symbolic) = new_would_change_existing(new, &existing.target);
                    *expected = PreviousValue::MustExistAndMatch(existing.target);
                    (effective, is_symbolic)
                } else {
                    (true, matches!(new, Target::Symbolic(_)))
                };

                let keep_lock_for_loose_source_delete = direct_to_packed_refs && matches!(new, Target::Object(_));
                if (is_effective && !direct_to_packed_refs) || is_symbolic {
                    lock.with_mut(|file| match new {
                        Target::Object(oid) => writeln!(file, "{oid}"),
                        Target::Symbolic(name) => writeln!(file, "ref: {}", name.0),
                    })?;
                    Some(lock.close()?)
                } else if keep_lock_for_loose_source_delete {
                    Some(lock.close()?)
                } else {
                    // The protected value selected a no-op. Keep its lock through commit or rollback
                    // without ever renaming the empty lockfile over the reference.
                    self.loose_ref_guards.push(lock.close()?);
                    None
                }
            }
        };
        change.lock = lock;
        Ok(())
    }
}

impl Transaction<'_, '_> {
    /// Prepare for calling [`commit(…)`][Transaction::commit()] in a way that can be rolled back perfectly.
    ///
    /// If the operation succeeds, the transaction can be committed or dropped to cause a rollback automatically.
    /// Rollbacks happen automatically on failure and they tend to be perfect.
    /// The original loose reference lock also protects same-value decisions until commit or rollback.
    pub fn prepare(
        self,
        edits: impl IntoIterator<Item = RefEdit>,
        ref_files_lock_fail_mode: gix_lock::acquire::Fail,
        packed_refs_lock_fail_mode: gix_lock::acquire::Fail,
    ) -> Result<Self, Error> {
        self.prepare_inner(
            &mut edits.into_iter(),
            ref_files_lock_fail_mode,
            packed_refs_lock_fail_mode,
        )
    }

    fn prepare_inner(
        mut self,
        edits: &mut dyn Iterator<Item = RefEdit>,
        ref_files_lock_fail_mode: gix_lock::acquire::Fail,
        packed_refs_lock_fail_mode: gix_lock::acquire::Fail,
    ) -> Result<Self, Error> {
        assert!(self.updates.is_none(), "BUG: Must not call prepare(…) multiple times");
        let store = self.store;
        let mut updates: Vec<_> = edits
            .map(|update| Edit {
                update,
                lock: None,
                parent_index: None,
                reflog_previous_oid: None,
                symbolic_reflog_oids: None,
                force_reflog_update: false,
            })
            .collect();
        updates
            .pre_process(
                &mut |name| {
                    let symbolic_refs_are_never_packed = None;
                    store
                        .find_existing_inner(name, symbolic_refs_are_never_packed)
                        .map(|r| r.target)
                        .ok()
                },
                &mut |idx, update| Edit {
                    update,
                    lock: None,
                    parent_index: Some(idx),
                    reflog_previous_oid: None,
                    symbolic_reflog_oids: None,
                    force_reflog_update: false,
                },
            )
            .map_err(Error::PreprocessingFailed)?;

        let pack_updates = !matches!(self.packed_refs, PackedRefs::DeletionsOnly);
        if pack_updates || self.store.packed_refs_path().is_file() || self.store.packed_refs_lock_path().is_file() {
            let mut edits_for_packed_transaction = Vec::<RefEdit>::new();
            let mut needs_packed_refs_lookups = false;
            for edit in &updates {
                let log_mode = match edit.update.change {
                    Change::Update {
                        log: LogChange { mode, .. },
                        ..
                    } => mode,
                    Change::Delete { log, .. } => log,
                };
                if log_mode == RefLog::Only {
                    continue;
                }
                let name = match possibly_adjust_name_for_prefixes(edit.update.name.as_ref()) {
                    Some(n) => n,
                    None => continue,
                };
                needs_packed_refs_lookups = true;
                let writes_packed = match &edit.update.change {
                    Change::Delete { .. } => true,
                    Change::Update { new, .. } => pack_updates && matches!(new, Target::Object(_)),
                };
                if writes_packed {
                    edits_for_packed_transaction.push(RefEdit {
                        name,
                        ..edit.update.clone()
                    });
                }
            }

            if needs_packed_refs_lookups {
                let transaction = self.store.packed_transaction(packed_refs_lock_fail_mode)?;
                self.packed_transaction = Some(match &mut self.packed_refs {
                    PackedRefs::DeletionsAndNonSymbolicUpdatesRemoveLooseSourceReference(f)
                    | PackedRefs::DeletionsAndNonSymbolicUpdates(f) => {
                        transaction.prepare(&mut edits_for_packed_transaction.into_iter(), &**f)?
                    }
                    PackedRefs::DeletionsOnly => {
                        transaction.prepare(&mut edits_for_packed_transaction.into_iter(), &gix_object::find::Never)?
                    }
                });
            }
        }

        for cid in 0..updates.len() {
            let change = &mut updates[cid];
            if let Err(err) = self.lock_ref_and_apply_change(ref_files_lock_fail_mode, change) {
                let err = match err {
                    Error::LockAcquire {
                        source,
                        full_name: _bogus,
                    } => Error::LockAcquire {
                        source,
                        full_name: {
                            let mut cursor = change.parent_index;
                            let mut ref_name = change.name();
                            while let Some(parent_idx) = cursor {
                                let parent = &updates[parent_idx];
                                if parent.parent_index.is_none() {
                                    ref_name = parent.name();
                                } else {
                                    cursor = parent.parent_index;
                                }
                            }
                            ref_name
                        },
                    },
                    other => other,
                };
                return Err(err);
            }

            // traverse parent chain from leaf/peeled ref and set the leaf previous oid accordingly
            // to help with their reflog entries
            if let (Some(crate::TargetRef::Object(oid)), Some(parent_idx)) =
                (change.update.change.previous_value(), change.parent_index)
            {
                let oid = oid.to_owned();
                let mut parent_idx_cursor = Some(parent_idx);
                while let Some(parent) = parent_idx_cursor.take().map(|idx| &mut updates[idx]) {
                    parent_idx_cursor = parent.parent_index;
                    parent.reflog_previous_oid = Some(oid);
                }
            }
        }
        let mut creations = std::collections::BTreeSet::new();
        for edit in &updates {
            if let Change::Update { expected, log, .. } = &edit.update.change {
                // Existing loose and packed refs have already supplied their previous target.
                if log.mode == RefLog::Only || matches!(expected, PreviousValue::MustExistAndMatch(_)) {
                    continue;
                }
                if let Some(name) = possibly_adjust_name_for_prefixes(edit.update.name.as_ref()) {
                    let (base, relative) = store.reference_path_with_base(edit.update.name.as_ref());
                    if let Some((_, child)) = loose::iter::SortedLoosePaths::at(
                        &base.join(relative),
                        base.into_owned(),
                        None,
                        None,
                        store.precompose_unicode,
                    )
                    .next()
                    .transpose()?
                    {
                        return Err(Error::NameConflict {
                            name: edit.update.name.clone(),
                            existing: child,
                        });
                    }
                    creations.insert(packed::transaction::storage_name(
                        name,
                        store.precompose_unicode,
                        store.namespace.as_ref(),
                    ));
                }
            }
        }
        if !creations.is_empty() {
            check_available_names(
                &creations,
                self.packed_transaction.as_ref().and_then(packed::Transaction::buffer),
            )?;
            if self.packed_transaction.is_none() {
                // Independent loose creations can prepare together. Lock packed-refs and check again
                // before publishing, in case a pack first appears while they are prepared.
                self.deferred_packed_check = Some((creations, packed_refs_lock_fail_mode));
            }
        }
        self.updates = Some(updates);
        Ok(self)
    }

    /// Rollback all intermediate state and return the `RefEdits` as we know them thus far.
    ///
    /// Note that they have been altered compared to what was initially provided as they have
    /// been split and know about their current state on disk.
    ///
    /// # Note
    ///
    /// A rollback happens automatically as this instance is dropped as well.
    pub fn rollback(self) -> Vec<RefEdit> {
        self.updates
            .map(|updates| updates.into_iter().map(|u| u.update).collect())
            .unwrap_or_default()
    }
}

pub(super) fn check_available_names(
    creations: &std::collections::BTreeSet<FullName>,
    packed: Option<&packed::Buffer>,
) -> Result<(), Error> {
    use gix_object::bstr::ByteSlice;
    for name in creations {
        let conflict = |existing: &FullNameRef| Error::NameConflict {
            name: name.clone(),
            existing: existing.to_owned(),
        };
        for slash in name.as_bstr().find_iter(b"/") {
            let ancestor = FullNameRef::new_unchecked(name.as_bstr()[..slash].as_bstr());
            if creations.contains(ancestor) {
                return Err(conflict(ancestor));
            }
            if let Some(buffer) = packed {
                if buffer.try_find_full_name(ancestor)?.is_some() {
                    return Err(conflict(ancestor));
                }
            }
        }
        if let Some(buffer) = packed {
            if buffer.try_find_full_name(name.as_ref())?.is_some() {
                return Err(conflict(name.as_ref()));
            }
            let mut prefix = name.0.clone();
            prefix.push(b'/');
            if let Some(child) = buffer.iter_prefixed(prefix)?.next().transpose()? {
                return Err(conflict(child.name));
            }
        }
    }
    Ok(())
}

fn possibly_adjust_name_for_prefixes(name: &FullNameRef) -> Option<FullName> {
    match name.category_and_short_name() {
        Some((c, sn)) => {
            use crate::Category::*;
            let sn = FullNameRef::new_unchecked(sn);
            match c {
                Bisect | Rewritten | WorktreePrivate | LinkedPseudoRef { .. } | PseudoRef | MainPseudoRef => None,
                Tag | LocalBranch | RemoteBranch | Note => name.into(),
                MainRef | LinkedRef { .. } => sn.category().is_none_or(|cat| !cat.is_worktree_private()).then_some(sn),
            }
            .map(ToOwned::to_owned)
        }
        None => Some(name.to_owned()), // allow (uncategorized/very special) refs to be packed
    }
}

mod error {
    use gix_object::bstr::BString;

    use crate::{
        Target,
        store_impl::{file, packed},
    };

    /// The error returned by various [`Transaction`][super::Transaction] methods.
    #[derive(Debug, thiserror::Error)]
    #[expect(missing_docs)]
    pub enum Error {
        #[error("The packed ref buffer could not be loaded")]
        Packed(#[from] packed::buffer::open::Error),
        #[error("The lock for the packed-ref file could not be obtained")]
        PackedTransactionAcquire(#[source] gix_lock::acquire::Error),
        #[error("The packed transaction could not be prepared")]
        PackedTransactionPrepare(#[from] packed::transaction::prepare::Error),
        #[error("The packed ref file could not be parsed")]
        PackedFind(#[from] packed::find::Error),
        #[error("Could not iterate the packed reference names")]
        PackedIteration(#[from] packed::iter::Error),
        #[error("Cannot create {name:?} because it conflicts with {existing:?}")]
        NameConflict {
            name: crate::FullName,
            existing: crate::FullName,
        },
        #[error("Edit preprocessing failed with an error")]
        PreprocessingFailed(#[source] std::io::Error),
        #[error("A lock could not be obtained for reference {full_name:?}")]
        LockAcquire {
            source: gix_lock::acquire::Error,
            full_name: BString,
        },
        #[error("An IO error occurred while applying an edit")]
        Io(#[from] std::io::Error),
        #[error("The reference {full_name:?} for deletion did not exist or could not be parsed")]
        DeleteReferenceMustExist { full_name: BString },
        #[error(
            "Reference {full_name:?} was not supposed to exist when writing it with value {new:?}, but actual content was {actual:?}"
        )]
        MustNotExist {
            full_name: BString,
            actual: Target,
            new: Target,
        },
        #[error("Reference {full_name:?} was supposed to exist with value {expected}, but didn't.")]
        MustExist { full_name: BString, expected: Target },
        #[error("The reference {full_name:?} should have content {expected}, actual content was {actual}")]
        ReferenceOutOfDate {
            full_name: BString,
            expected: Target,
            actual: Target,
        },
        #[error("Could not read reference")]
        ReferenceDecode(#[from] file::loose::reference::decode::Error),
    }

    impl From<file::packed::transaction::Error> for Error {
        fn from(err: file::packed::transaction::Error) -> Self {
            match err {
                file::packed::transaction::Error::BufferOpen(err) => err.into(),
                file::packed::transaction::Error::TransactionLock(err) => Error::PackedTransactionAcquire(err),
            }
        }
    }
}

pub use error::Error;
