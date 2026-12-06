#!/bin/sh
cd "$(dirname "$0")"
exec ../../target/release/plugcode serve -q -c plugcode.toml
