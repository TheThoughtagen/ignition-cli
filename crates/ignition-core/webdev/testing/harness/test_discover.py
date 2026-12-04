"""discover(project, include_inherited): project-scoped discovery."""

import os
import shutil


def _discover(*args):
	import testing.runner
	return testing.runner.discover(*args)


def test_own_only():
	assert _discover("Child") == ["child.__tests__", "shared.__tests__"]


def test_inherited():
	assert _discover("Child", True) == [
		"child.__tests__", "pkg.__tests__", "shared.__tests__"]


def test_never_other_projects():
	for found in (_discover("Child"), _discover("Child", True)):
		assert "other.__tests__" not in found


def test_missing_parent():
	assert _discover("Orphan", True) == ["orphan.__tests__"]


def test_cycle_terminates():
	assert _discover("CycA", True) == ["cyca.__tests__", "cycb.__tests__"]


def test_legacy_layout():
	assert _discover("Legacy") == ["pkg.__TESTS__"]


def test_project_required():
	try:
		_discover("")
	except ValueError:
		return
	raise AssertionError("expected ValueError for an empty project")


def test_framework_version():
	import testing.runner
	assert testing.runner.FRAMEWORK_VERSION == "2.0.1"


def test_shadowed_module_resolves_to_child():
	import testing.runner
	bases = testing.runner._script_bases(
		testing.runner._project_chain("Child", True))
	assert "/Child/" in bases[0].replace("\\", "/")
	assert "/Parent/" in bases[1].replace("\\", "/")


def test_traversal_project_name_refused():
	for name in ("../Child", "Child/../Other", "..", "a\\b"):
		try:
			_discover(name)
		except ValueError:
			continue
		raise AssertionError("expected ValueError for %r" % name)


def _write(path, text):
	handle = open(path, "w")
	try:
		handle.write(text)
	finally:
		handle.close()


def test_non_string_parent_ends_the_chain():
	projects = os.path.join(os.environ["IGN_TESTING_DATA_DIR"], "projects")
	root = os.path.join(projects, "Badparent")
	module_dir = os.path.join(root, "ignition", "script-python", "resources", "bad", "__tests__")
	try:
		os.makedirs(module_dir)
		_write(os.path.join(root, "project.json"), '{"title": "Badparent", "parent": 123}\n')
		_write(os.path.join(module_dir, "code.py"), "x = 1\n")
		assert _discover("Badparent", True) == ["bad.__tests__"]
	finally:
		shutil.rmtree(root, ignore_errors=True)
