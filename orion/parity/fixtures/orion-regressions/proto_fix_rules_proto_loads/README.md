# proto's fix moves rules_proto loads to protobuf

Where `MODULE.bazel` depends on protobuf, Gazelle's proto `Fix` replaces each
symbol loaded from the deprecated `@rules_proto//proto:defs.bzl` with a load
from its file under protobuf's apparent name, and logs a symbol it does not
know.
