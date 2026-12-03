#!/usr/bin/env bash
# Run the Jython testing-framework harness off-gateway.
# Usage: scripts/test-framework.sh [name-filter ...]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
HARNESS="$ROOT/crates/ignition-core/webdev/testing/harness"
JYTHON_VERSION="2.7.3"
JAR="$ROOT/target/jython/jython-standalone-$JYTHON_VERSION.jar"

if [ ! -f "$JAR" ]; then
	mkdir -p "$(dirname "$JAR")"
	curl -fsSL -o "$JAR.tmp" \
		"https://repo1.maven.org/maven2/org/python/jython-standalone/$JYTHON_VERSION/jython-standalone-$JYTHON_VERSION.jar"
	mv "$JAR.tmp" "$JAR"
fi

export IGN_TESTING_DATA_DIR="$HARNESS/fixtures/data"
exec java -Dpython.cachedir.skip=true -jar "$JAR" "$HARNESS/run.py" "$@"
