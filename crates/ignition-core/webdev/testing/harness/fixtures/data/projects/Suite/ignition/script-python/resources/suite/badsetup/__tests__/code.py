from testing.decorators import test, setup

@setup
def before():
	raise RuntimeError("setup broke")

@test
def test_never():
	pass
