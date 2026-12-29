# A grpc_only cc_grpc_library indexes its headers from an excluded BUILD file

`grpc_only/BUILD.bazel` excludes itself (`# gazelle:exclude BUILD.bazel`), so the
walk reads it as the directory's BUILD file but leaves it out of the directory's
files. Its `cc_grpc_library` `service_grpc` is `grpc_only` and names the
`proto_library` `example_proto` of the same file, so gazelle_cc indexes
`grpc_only/example_service.grpc.pb.h` from that rule's `srcs`, found in the
BUILD file it loaded (`findRule`), and `use.cc`'s include resolves to
`//grpc_only:service_grpc`. Looking for the BUILD file among the directory's
files finds none and indexes nothing, and the include falls back to the
`proto_library`'s derived name, `//grpc_only:example_cc_grpc`. Settled by the
reference.
