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


def test_bundled_sentinel_passes():
	"""The bundle's own testing.__tests__ sentinel must stay green."""
	import os
	import types
	path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "ignition",
	                    "script-python", "resources", "testing", "__tests__", "code.py")
	module = types.ModuleType("testing.__tests__")
	exec compile(open(path).read(), path, "exec") in module.__dict__
	tests = [getattr(module, n) for n in dir(module)
	         if getattr(getattr(module, n), "_is_test", False)]
	assert tests
	for fn in tests:
		fn()
