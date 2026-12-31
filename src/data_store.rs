// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::{hash_map, HashMap};
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use lightning::util::persist::KVStoreSync;
use lightning::util::ser::{Readable, Writeable};

use crate::logger::{log_error, LdkLogger};
use crate::types::DynStore;
use crate::Error;

pub(crate) trait StorableObject: Clone + Readable + Writeable {
	type Id: StorableObjectId;
	type Update: StorableObjectUpdate<Self>;

	fn id(&self) -> Self::Id;
	fn update(&mut self, update: &Self::Update) -> bool;
	fn to_update(&self) -> Self::Update;
}

pub(crate) trait StorableObjectId: std::hash::Hash + PartialEq + Eq {
	fn encode_to_hex_str(&self) -> String;
}

pub(crate) trait StorableObjectUpdate<SO: StorableObject> {
	fn id(&self) -> SO::Id;
}

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub(crate) enum DataStoreUpdateResult {
	Updated,
	Unchanged,
	NotFound,
}

pub(crate) struct DataStore<SO: StorableObject, L: Deref>
where
	L::Target: LdkLogger,
{
	objects: Mutex<HashMap<SO::Id, SO>>,
	primary_namespace: String,
	secondary_namespace: String,
	kv_store: Arc<DynStore>,
	logger: L,
}

impl<SO: StorableObject, L: Deref> DataStore<SO, L>
where
	L::Target: LdkLogger,
{
	pub(crate) fn new(
		objects: Vec<SO>, primary_namespace: String, secondary_namespace: String,
		kv_store: Arc<DynStore>, logger: L,
	) -> Self {
		let objects =
			Mutex::new(HashMap::from_iter(objects.into_iter().map(|obj| (obj.id(), obj))));
		Self { objects, primary_namespace, secondary_namespace, kv_store, logger }
	}

	pub(crate) fn insert(&self, object: SO) -> Result<bool, Error> {
		let mut locked_objects = self.objects.lock().unwrap();

		self.persist(&object)?;
		let updated = locked_objects.insert(object.id(), object).is_some();
		Ok(updated)
	}

	/// Inserts `object` unless `keep` holds for the object already stored under its ID. Returns
	/// whether it was inserted, and what was stored before.
	pub(crate) fn insert_unless<F: FnOnce(&SO) -> bool>(
		&self, object: SO, keep: F,
	) -> Result<(bool, Option<SO>), Error> {
		let mut locked_objects = self.objects.lock().unwrap();

		let stored = locked_objects.get(&object.id()).cloned();
		if stored.as_ref().map_or(false, keep) {
			return Ok((false, stored));
		}
		self.persist(&object)?;
		locked_objects.insert(object.id(), object);
		Ok((true, stored))
	}

	/// Stores `replacement` in place of `object`, or nothing if that is `None`. Does nothing if
	/// something other than `object` is stored under its ID by now. Returns whether it was replaced.
	pub(crate) fn replace_unchanged(
		&self, object: &SO, replacement: Option<SO>,
	) -> Result<bool, Error>
	where
		SO: PartialEq,
	{
		let mut locked_objects = self.objects.lock().unwrap();

		let id = object.id();
		if locked_objects.get(&id) != Some(object) {
			return Ok(false);
		}
		if let Some(replacement) = replacement {
			self.persist(&replacement)?;
			locked_objects.insert(id, replacement);
		} else {
			self.remove_persisted(&id)?;
			locked_objects.remove(&id);
		}
		Ok(true)
	}

	pub(crate) fn insert_or_update(&self, object: SO) -> Result<bool, Error> {
		let mut locked_objects = self.objects.lock().unwrap();

		let updated;
		match locked_objects.entry(object.id()) {
			hash_map::Entry::Occupied(mut entry) => {
				let update = object.to_update();
				let mut updated_object = entry.get().clone();
				updated = updated_object.update(&update);
				if updated {
					self.persist(&updated_object)?;
					entry.insert(updated_object);
				}
			},
			hash_map::Entry::Vacant(entry) => {
				self.persist(&object)?;
				entry.insert(object);
				updated = true;
			},
		}

		Ok(updated)
	}

	pub(crate) fn remove(&self, id: &SO::Id) -> Result<(), Error> {
		let mut locked_objects = self.objects.lock().unwrap();

		if locked_objects.contains_key(id) {
			self.remove_persisted(id)?;
			locked_objects.remove(id);
		}
		Ok(())
	}

	pub(crate) fn get(&self, id: &SO::Id) -> Option<SO> {
		self.objects.lock().unwrap().get(id).cloned()
	}

	pub(crate) fn update(&self, update: &SO::Update) -> Result<DataStoreUpdateResult, Error> {
		self.update_or_create(update, |_| false, || None).map(|(res, _)| res)
	}

	/// Updates the object stored under the ID of `update` unless `keep` holds for it. If there is
	/// none, the one that `create` gives, if any, is updated and stored. Returns it if it changed.
	pub(crate) fn update_or_create<K: FnOnce(&SO) -> bool, C: FnOnce() -> Option<SO>>(
		&self, update: &SO::Update, keep: K, create: C,
	) -> Result<(DataStoreUpdateResult, Option<SO>), Error> {
		let mut locked_objects = self.objects.lock().unwrap();

		let stored = locked_objects.get(&update.id());
		if stored.map_or(false, keep) {
			return Ok((DataStoreUpdateResult::Unchanged, None));
		}
		let is_new = stored.is_none();
		let Some(mut object) = stored.cloned().or_else(create) else {
			return Ok((DataStoreUpdateResult::NotFound, None));
		};
		if !object.update(update) && !is_new {
			return Ok((DataStoreUpdateResult::Unchanged, None));
		}
		// Only changed once it is persisted, so that a failed update can be repeated.
		self.persist(&object)?;
		locked_objects.insert(update.id(), object.clone());
		Ok((DataStoreUpdateResult::Updated, Some(object)))
	}

	pub(crate) fn list_filter<F: FnMut(&&SO) -> bool>(&self, f: F) -> Vec<SO> {
		self.objects.lock().unwrap().values().filter(f).cloned().collect::<Vec<SO>>()
	}

	fn remove_persisted(&self, id: &SO::Id) -> Result<(), Error> {
		let store_key = id.encode_to_hex_str();
		KVStoreSync::remove(
			&*self.kv_store,
			&self.primary_namespace,
			&self.secondary_namespace,
			&store_key,
			false,
		)
		.map_err(|e| {
			log_error!(
				self.logger,
				"Removing object data for key {}/{}/{} failed due to: {}",
				&self.primary_namespace,
				&self.secondary_namespace,
				store_key,
				e
			);
			Error::PersistenceFailed
		})
	}

	fn persist(&self, object: &SO) -> Result<(), Error> {
		let store_key = object.id().encode_to_hex_str();
		let data = object.encode();
		KVStoreSync::write(
			&*self.kv_store,
			&self.primary_namespace,
			&self.secondary_namespace,
			&store_key,
			data,
		)
		.map_err(|e| {
			log_error!(
				self.logger,
				"Write for key {}/{}/{} failed due to: {}",
				&self.primary_namespace,
				&self.secondary_namespace,
				store_key,
				e
			);
			Error::PersistenceFailed
		})?;
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use lightning::impl_writeable_tlv_based;
	use lightning::util::test_utils::{TestLogger, TestStore};

	use super::*;
	use crate::hex_utils;
	use crate::io::test_utils::InMemoryStore;

	#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
	struct TestObjectId {
		id: [u8; 4],
	}

	impl StorableObjectId for TestObjectId {
		fn encode_to_hex_str(&self) -> String {
			hex_utils::to_string(&self.id)
		}
	}
	impl_writeable_tlv_based!(TestObjectId, { (0, id, required) });

	struct TestObjectUpdate {
		id: TestObjectId,
		data: [u8; 3],
	}
	impl StorableObjectUpdate<TestObject> for TestObjectUpdate {
		fn id(&self) -> TestObjectId {
			self.id
		}
	}

	#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
	struct TestObject {
		id: TestObjectId,
		data: [u8; 3],
	}

	impl StorableObject for TestObject {
		type Id = TestObjectId;
		type Update = TestObjectUpdate;

		fn id(&self) -> Self::Id {
			self.id
		}

		fn update(&mut self, update: &Self::Update) -> bool {
			if self.data != update.data {
				self.data = update.data;
				true
			} else {
				false
			}
		}

		fn to_update(&self) -> Self::Update {
			Self::Update { id: self.id, data: self.data }
		}
	}

	impl_writeable_tlv_based!(TestObject, {
		(0, id, required),
		(2, data, required),
	});

	#[test]
	fn data_is_persisted() {
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let logger = Arc::new(TestLogger::new());
		let primary_namespace = "datastore_test_primary".to_string();
		let secondary_namespace = "datastore_test_secondary".to_string();
		let data_store: DataStore<TestObject, Arc<TestLogger>> = DataStore::new(
			Vec::new(),
			primary_namespace.clone(),
			secondary_namespace.clone(),
			Arc::clone(&store),
			logger,
		);

		let id = TestObjectId { id: [42u8; 4] };
		assert!(data_store.get(&id).is_none());

		let store_key = id.encode_to_hex_str();

		// Check we start empty.
		assert!(KVStoreSync::read(&*store, &primary_namespace, &secondary_namespace, &store_key)
			.is_err());

		// Check we successfully store an object and return `false`
		let object = TestObject { id, data: [23u8; 3] };
		assert_eq!(Ok(false), data_store.insert(object.clone()));
		assert_eq!(Some(object), data_store.get(&id));
		assert!(KVStoreSync::read(&*store, &primary_namespace, &secondary_namespace, &store_key)
			.is_ok());

		// Test re-insertion returns `true`
		let mut override_object = object.clone();
		override_object.data = [24u8; 3];
		assert_eq!(Ok(true), data_store.insert(override_object));
		assert_eq!(Some(override_object), data_store.get(&id));

		// Check update returns `Updated`
		let update = TestObjectUpdate { id, data: [25u8; 3] };
		assert_eq!(Ok(DataStoreUpdateResult::Updated), data_store.update(&update));
		assert_eq!(data_store.get(&id).unwrap().data, [25u8; 3]);

		// Check no-op update yields `Unchanged`
		let update = TestObjectUpdate { id, data: [25u8; 3] };
		assert_eq!(Ok(DataStoreUpdateResult::Unchanged), data_store.update(&update));

		// Check bogus update yields `NotFound`
		let bogus_id = TestObjectId { id: [84u8; 4] };
		let update = TestObjectUpdate { id: bogus_id, data: [12u8; 3] };
		assert_eq!(Ok(DataStoreUpdateResult::NotFound), data_store.update(&update));

		// Check `insert_or_update` inserts unknown objects
		let iou_id = TestObjectId { id: [55u8; 4] };
		let iou_object = TestObject { id: iou_id, data: [34u8; 3] };
		assert_eq!(Ok(true), data_store.insert_or_update(iou_object.clone()));

		// Check `insert_or_update` doesn't update the same object
		assert_eq!(Ok(false), data_store.insert_or_update(iou_object.clone()));

		// Check `insert_or_update` updates if object changed
		let mut new_iou_object = iou_object;
		new_iou_object.data[0] += 1;
		assert_eq!(Ok(true), data_store.insert_or_update(new_iou_object));
	}

	#[test]
	fn insert_or_update_remains_retryable_after_write_failure() {
		let store: Arc<DynStore> = Arc::new(TestStore::new(true));
		let logger = Arc::new(TestLogger::new());
		let id = TestObjectId { id: [42u8; 4] };
		let original = TestObject { id, data: [1u8; 3] };
		let data_store = DataStore::new(
			vec![original],
			"datastore_retry_primary".to_string(),
			"datastore_retry_secondary".to_string(),
			store,
			logger,
		);

		let updated = TestObject { id, data: [2u8; 3] };
		assert_eq!(Err(Error::PersistenceFailed), data_store.insert_or_update(updated));
		assert_eq!(Some(original), data_store.get(&id));
		assert_eq!(Err(Error::PersistenceFailed), data_store.insert_or_update(updated));

		let new_id = TestObjectId { id: [84u8; 4] };
		let new_object = TestObject { id: new_id, data: [3u8; 3] };
		assert_eq!(Err(Error::PersistenceFailed), data_store.insert_or_update(new_object));
		assert_eq!(None, data_store.get(&new_id));
		assert_eq!(Err(Error::PersistenceFailed), data_store.insert_or_update(new_object));
	}

	#[test]
	fn nothing_changes_after_write_failure() {
		let store: Arc<DynStore> = Arc::new(TestStore::new(true));
		let logger = Arc::new(TestLogger::new());
		let id = TestObjectId { id: [42u8; 4] };
		let original = TestObject { id, data: [1u8; 3] };
		let data_store = DataStore::new(
			vec![original],
			"datastore_retry_primary".to_string(),
			"datastore_retry_secondary".to_string(),
			store,
			logger,
		);

		let update = TestObjectUpdate { id, data: [2u8; 3] };
		for _ in 0..2 {
			assert_eq!(Err(Error::PersistenceFailed), data_store.update(&update));
			assert_eq!(Some(original), data_store.get(&id));
		}

		let new_object = TestObject { id, data: [3u8; 3] };
		assert_eq!(Err(Error::PersistenceFailed), data_store.insert_unless(new_object, |_| false));
		assert_eq!(Some(original), data_store.get(&id));
		assert_eq!(Ok((false, Some(original))), data_store.insert_unless(new_object, |_| true));

		let replaced = data_store.replace_unchanged(&original, Some(new_object));
		assert_eq!(Err(Error::PersistenceFailed), replaced);
		assert_eq!(Err(Error::PersistenceFailed), data_store.replace_unchanged(&original, None));
		assert_eq!(Err(Error::PersistenceFailed), data_store.remove(&id));
		assert_eq!(Some(original), data_store.get(&id));
	}

	#[test]
	fn only_the_unchanged_object_is_replaced() {
		let store: Arc<DynStore> = Arc::new(InMemoryStore::new());
		let id = TestObjectId { id: [42u8; 4] };
		let original = TestObject { id, data: [1u8; 3] };
		let changed = TestObject { id, data: [2u8; 3] };
		let data_store = DataStore::new(
			vec![changed],
			"datastore_replace_primary".to_string(),
			"datastore_replace_secondary".to_string(),
			store,
			Arc::new(TestLogger::new()),
		);

		for replacement in [Some(original), None] {
			assert_eq!(Ok(false), data_store.replace_unchanged(&original, replacement));
			assert_eq!(Some(changed), data_store.get(&id));
		}

		assert_eq!(Ok(true), data_store.replace_unchanged(&changed, Some(original)));
		assert_eq!(Some(original), data_store.get(&id));
		assert_eq!(Ok(true), data_store.replace_unchanged(&original, None));
		assert_eq!(None, data_store.get(&id));
	}
}
