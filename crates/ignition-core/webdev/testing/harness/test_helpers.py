"""helpers.write_dataset_tag's String-tag fallback (re-configure as DataSet)."""

import types


class _Quality(object):
	def __init__(self, good=True):
		self.good = good

	def isGood(self):
		return self.good


class _DataSet(object):
	def __init__(self, rows):
		self.rows = rows

	def getRowCount(self):
		return len(self.rows)


class _QualifiedValue(object):
	def __init__(self, value, good=True):
		self.value = value
		self.quality = _Quality(good)


class _Tag(object):
	"""A fake tag: a String tag stores a written DataSet's toString();
	configure() to DataSet makes later writes land as a DataSet."""

	def __init__(self, data_type="String", read_good=True, configure_good=True,
	             convert=True):
		self.data_type = data_type
		self.value = None
		self.read_good = read_good
		self.configure_good = configure_good
		self.convert = convert
		self.writes = 0
		self.configures = []

	def write(self, paths, values):
		self.writes += 1
		value = values[0]
		self.value = value if self.data_type == "DataSet" else "Dataset [1R x 1C]"
		return [_Quality()]

	def read(self, paths):
		if not self.read_good:
			return [_QualifiedValue(None, good=False)]
		return [_QualifiedValue(self.value)]

	def configure(self, base_path, tags, policy):
		self.configures.append((base_path, tags, policy))
		if self.configure_good and self.convert:
			self.data_type = tags[0]["dataType"]
		return [_Quality(self.configure_good)]


def _fake_system(fake_tag):
	system = types.ModuleType("system")
	dataset = types.ModuleType("system.dataset")
	dataset.toDataSet = lambda columns, rows: _DataSet(rows)
	tag = types.ModuleType("system.tag")
	tag.writeBlocking = fake_tag.write
	tag.readBlocking = fake_tag.read
	tag.configure = fake_tag.configure
	system.dataset = dataset
	system.tag = tag
	return system


def _write_to(fake_tag, tag_path="[default]Folder/Tag"):
	import testing.helpers as helpers
	original = helpers.system
	helpers.system = _fake_system(fake_tag)
	try:
		return helpers.write_dataset_tag(tag_path, ["a"], ["Int4"], [[1]])
	finally:
		helpers.system = original


def _write(tag_path):
	fake_tag = _Tag()
	result = _write_to(fake_tag, tag_path)
	assert result["success"], result
	assert len(fake_tag.configures) == 1, fake_tag.configures
	return fake_tag.configures[0]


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


def test_bad_quality_readback_fails_without_reconfiguring():
	fake_tag = _Tag(read_good=False)
	result = _write_to(fake_tag)
	assert not result["success"], result
	assert result["error"], result
	assert fake_tag.configures == [], fake_tag.configures
	assert fake_tag.data_type == "String"


def test_failed_configure_fails_without_retrying():
	fake_tag = _Tag(configure_good=False)
	result = _write_to(fake_tag)
	assert not result["success"], result
	assert result["error"], result
	assert len(fake_tag.configures) == 1
	assert fake_tag.writes == 1, fake_tag.writes


def test_conversion_that_leaves_a_string_is_a_failure():
	# configure() reports Good but the tag is still a String.
	fake_tag = _Tag(convert=False)
	result = _write_to(fake_tag)
	assert not result["success"], result
	assert result["error"], result


def test_bad_readback_after_conversion_is_a_failure():
	fake_tag = _Tag()
	original_configure = fake_tag.configure

	def configure_then_go_bad(base_path, tags, policy):
		fake_tag.read_good = False
		return original_configure(base_path, tags, policy)
	fake_tag.configure = configure_then_go_bad
	result = _write_to(fake_tag)
	assert not result["success"], result


def test_conversion_succeeds_with_a_dataset_readback():
	fake_tag = _Tag()
	result = _write_to(fake_tag)
	assert result["success"], result
	assert result["rowCount"] == 1
	assert fake_tag.data_type == "DataSet"
	assert fake_tag.writes == 2


def test_dataset_tag_is_written_directly():
	fake_tag = _Tag(data_type="DataSet")
	result = _write_to(fake_tag)
	assert result["success"], result
	assert fake_tag.configures == []
	assert fake_tag.writes == 1
