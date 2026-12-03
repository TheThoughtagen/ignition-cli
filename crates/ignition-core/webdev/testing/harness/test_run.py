"""run(): the single entry point."""

import os
import shutil
import sys
import types

MIXED = "suite.mixed.__tests__"


def _runner():
	import testing.runner
	return testing.runner


def _recorder():
	recorder = types.ModuleType("harness_calls")
	recorder.calls = []
	sys.modules["harness_calls"] = recorder
	return recorder


def _by_name(module_result):
	return dict((r["name"], r) for r in module_result["results"])


def _write(path, text):
	handle = open(path, "w")
	try:
		handle.write(text)
	finally:
		handle.close()


def _raises_value_error(**kwargs):
	try:
		_runner().run("Suite", **kwargs)
	except ValueError:
		return True
	return False


def test_counts():
	result = _runner().run("Suite", module=MIXED)
	assert result["passed"] == 2, result
	assert result["failed"] == 1
	assert result["errors"] == 1
	assert result["skipped"] == 1
	assert result["total"] == 5
	assert result["framework_version"] == "2.0.0"
	assert [m["module"] for m in result["modules"]] == [MIXED]


def test_unit_mode_skips_integration_fn():
	result = _runner().run("Suite", module=MIXED, mode="unit")
	entry = _by_name(result["modules"][0])["test_integration_db"]
	assert entry["status"] == "skipped"
	assert entry["message"] == "integration test skipped in unit mode"


def test_unit_mode_skips_e2e_module():
	unit = [m["module"] for m in _runner().run("Suite", mode="unit")["modules"]]
	full = [m["module"] for m in _runner().run("Suite")["modules"]]
	assert "suite.flow_e2e.__tests__" not in unit
	assert "suite.flow_e2e.__tests__" in full


def test_single_test():
	recorder = _recorder()
	result = _runner().run("Suite", module=MIXED, test="test_pass")
	assert [r["name"] for r in result["modules"][0]["results"]] == ["test_pass"]
	assert recorder.calls == ["setup", "test_pass", "teardown"]


def test_unknown_single_test_is_an_error():
	result = _runner().run("Suite", module=MIXED, test="test_nope")
	assert result["errors"] == 1
	assert result["passed"] == 0


def test_test_requires_module():
	assert _raises_value_error(test="test_pass")


def test_module_and_package_exclusive():
	assert _raises_value_error(module=MIXED, package="suite")


def test_bad_mode_refused():
	assert _raises_value_error(mode="fast")


def test_package_filter():
	modules = [m["module"] for m in _runner().run("Suite", package="suite.mixed")["modules"]]
	assert modules == [MIXED]


def test_exclude():
	modules = [m["module"] for m in _runner().run("Suite", exclude=["suite.mixed"])["modules"]]
	assert MIXED not in modules
	assert "suite.badsetup.__tests__" in modules


def test_setup_failure_reported():
	result = _runner().run("Suite", module="suite.badsetup.__tests__")
	assert result["modules"][0]["results"][0]["name"] == "(setup)"
	assert result["errors"] == 1


def test_progress_callback():
	seen = []
	result = _runner().run("Suite", on_module_done=lambda m: seen.append(m["module"]))
	assert seen == [m["module"] for m in result["modules"]]
	assert seen == sorted(seen)
	assert len(seen) == 3


def test_import_error_then_fixed():
	projects = os.path.join(os.environ["IGN_TESTING_DATA_DIR"], "projects")
	scratch = os.path.join(projects, "Scratch")
	module_dir = os.path.join(scratch, "ignition", "script-python", "resources", "scratch", "__tests__")
	try:
		os.makedirs(module_dir)
		_write(os.path.join(scratch, "project.json"), '{"title": "Scratch"}\n')
		code = os.path.join(module_dir, "code.py")
		_write(code, "raise RuntimeError('half-written')\n")
		first = _runner().run("Scratch")
		assert first["modules"][0]["results"][0]["name"] == "(module import)"
		_write(code,
			"from testing.decorators import test\n\n@test\ndef test_ok():\n\tpass\n")
		second = _runner().run("Scratch")
		assert second["passed"] == 1, second
		assert "scratch.__tests__" not in sys.modules
	finally:
		shutil.rmtree(scratch, ignore_errors=True)


def test_module_must_be_a_discovered_test_module():
	assert _raises_value_error(module="testing.runner")
	assert _raises_value_error(module="other.__tests__")


def test_package_matching_nothing_is_refused():
	assert _raises_value_error(package="suite.nothing_here")


def test_module_removed_by_unit_mode_is_refused():
	assert _raises_value_error(module="suite.flow_e2e.__tests__", mode="unit")


def test_module_removed_by_exclude_is_refused():
	assert _raises_value_error(module=MIXED, exclude=["suite.mixed"])
