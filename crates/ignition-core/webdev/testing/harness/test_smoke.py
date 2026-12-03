"""Smoke: the framework package seeds and imports off-gateway."""


def test_framework_imports():
	import testing.runner
	import testing.assertions
	import testing.decorators
	assert testing.runner is not None
	assert testing.decorators.test is not None
	testing.assertions.assert_equal(1, 1)


def test_data_dir_env_rung_comes_first():
	import os
	import testing.runner
	assert testing.runner._data_dirs()[0] == os.environ["IGN_TESTING_DATA_DIR"]
