#!/bin/sh
set -e
exec node "$(dirname "$0")/build-web.mjs"
