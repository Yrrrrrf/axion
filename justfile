set shell := ["nu", "-c"]
set script-interpreter := ["nu"]

import 'scripts/_shared.just'
import 'scripts/dev.just'
import 'scripts/test.just'
import 'scripts/check.just'
import 'scripts/deploy.just'
import 'scripts/dotnet.just'
