import sys
from testing.decorators import test, skip, setup, teardown
from testing.assertions import assert_equal


def _record(event):
	recorder = sys.modules.get("harness_calls")
	if recorder is not None:
		recorder.calls.append(event)


@setup
def before():
	_record("setup")


@teardown
def after():
	_record("teardown")


@test
def test_pass():
	_record("test_pass")


@test
def test_fail():
	assert_equal(1, 2)


@test
def test_error():
	raise RuntimeError("boom")


@test
def test_integration_db():
	_record("test_integration_db")


@skip("not today")
@test
def test_skipped():
	pass
