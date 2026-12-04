"""helpers.write_dataset_tag's String-tag fallback (re-configure as DataSet)."""

import types


class _Quality(object):
	def isGood(self):
		return True


class _DataSet(object):
	def __init__(self, rows):
		self.rows = rows

	def getRowCount(self):
		return len(self.rows)


def _fake_system(calls):
	"""A system stub whose first write lands as a String (no DataSet
	read-back), forcing the configure-and-retry fallback."""
	system = types.ModuleType("system")
	dataset = types.ModuleType("system.dataset")
	dataset.toDataSet = lambda columns, rows: _DataSet(rows)
	tag = types.ModuleType("system.tag")
	tag.writeBlocking = lambda paths, values: [_Quality()]
	tag.readBlocking = lambda paths: [_ReadBack()]

	def configure(base_path, tags, policy):
		calls.append((base_path, tags, policy))
	tag.configure = configure
	system.dataset = dataset
	system.tag = tag
	return system


class _ReadBack(object):
	value = "Dataset [1R x 1C]"


def _write(tag_path):
	import testing.helpers as helpers
	calls = []
	original = helpers.system
	helpers.system = _fake_system(calls)
	try:
		result = helpers.write_dataset_tag(tag_path, ["a"], ["Int4"], [[1]])
	finally:
		helpers.system = original
	assert result["success"], result
	assert len(calls) == 1, calls
	return calls[0]


def test_fallback_splits_a_nested_path():
	base_path, tags, _ = _write("[default]Folder/Sub/Tag")
	assert base_path == "[default]Folder/Sub", base_path
	assert tags[0]["name"] == "Tag", tags


def test_fallback_splits_a_provider_root_path():
	base_path, tags, _ = _write("[default]Tag")
	assert base_path == "[default]", base_path
	assert tags[0]["name"] == "Tag", tags


def test_fallback_merges_rather_than_overwrites():
	_, tags, policy = _write("[default]Folder/Tag")
	assert policy == "m", policy
	assert tags[0]["dataType"] == "DataSet"
