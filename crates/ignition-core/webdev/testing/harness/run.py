"""Off-gateway Jython harness for the testing framework.

Seeds the `testing` package into sys.modules from the bundle's
framework directory (the same seeding the testing/run route does on a
gateway), then runs every `test_*` function in every `test_*.py` file
beside this script. Exits 1 on any failure.

Run via scripts/test-framework.sh (sets IGN_TESTING_DATA_DIR to the
fixture data dir so discovery never touches a real gateway).
"""

import os
import sys
import types
import traceback

from java.lang import Throwable

HARNESS_DIR = os.path.dirname(os.path.abspath(__file__))
FRAMEWORK_DIR = os.path.join(
	HARNESS_DIR, "..", "ignition", "script-python", "resources", "testing")
FRAMEWORK_MODULES = ("assertions", "decorators", "helpers", "reporter", "runner")


def install_system_stub():
	"""A bare `system` module: off-gateway, every call raises, so code
	paths that probe the gateway (e.g. the data-dir tag read) fall
	through to their next rung exactly as on a gateway without them."""
	if "system" in sys.modules:
		return
	def unavailable(*args, **kwargs):
		raise RuntimeError("system.* is not available off-gateway")
	system = types.ModuleType("system")
	for sub in ("tag", "util", "db", "date", "dataset"):
		mod = types.ModuleType("system." + sub)
		mod.__getattr__ = unavailable
		mod.readBlocking = unavailable
		mod.writeBlocking = unavailable
		setattr(system, sub, mod)
		sys.modules["system." + sub] = mod
	sys.modules["system"] = system
	import __builtin__
	__builtin__.system = system


def seed_testing():
	"""(Re)build the `testing` package in sys.modules from disk."""
	for name in list(sys.modules.keys()):
		if name == "testing" or name.startswith("testing."):
			del sys.modules[name]
	package = types.ModuleType("testing")
	package.__path__ = []
	sys.modules["testing"] = package
	for module_name in FRAMEWORK_MODULES:
		path = os.path.join(FRAMEWORK_DIR, module_name, "code.py")
		module = types.ModuleType("testing." + module_name)
		sys.modules["testing." + module_name] = module
		setattr(package, module_name, module)
		source = open(path).read()
		exec compile(source, path, "exec") in module.__dict__


def main(argv):
	install_system_stub()
	only = argv[1:]
	files = sorted(f for f in os.listdir(HARNESS_DIR)
	               if f.startswith("test_") and f.endswith(".py"))
	passed = 0
	failed = []
	for file_name in files:
		seed_testing()
		path = os.path.join(HARNESS_DIR, file_name)
		namespace = {"__name__": file_name[:-3], "__file__": path}
		exec compile(open(path).read(), path, "exec") in namespace
		names = sorted(n for n in namespace
		               if n.startswith("test_") and callable(namespace[n]))
		for name in names:
			label = "%s::%s" % (file_name, name)
			if only and not any(o in label for o in only):
				continue
			try:
				namespace[name]()
				passed += 1
				print("PASS %s" % label)
			except (Exception, Throwable):
				# A Java exception is not an Exception under Jython; one
				# escaping a test must fail that test, not end the harness.
				failed.append(label)
				print("FAIL %s\n%s" % (label, traceback.format_exc()))
	print("%d passed, %d failed" % (passed, len(failed)))
	return 1 if failed else 0


if __name__ == "__main__":
	sys.exit(main(sys.argv))
