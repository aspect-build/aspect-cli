# A grpc_only cc_grpc_library indexes its headers from a custom-named BUILD file

`# gazelle:build_file_name BUILD.gazelle` at the root, and `grpc_only` holds its
rules in `BUILD.gazelle`. Its `cc_grpc_library` `service_grpc` is `grpc_only` and
names the `proto_library` `example_proto` of the same file, so gazelle_cc indexes
`grpc_only/example_service.grpc.pb.h` from that rule's `srcs`, found in the BUILD
file it loaded (`findRule`), and `use.cc`'s include resolves to
`//grpc_only:service_grpc`. Orion reads the file through the `build` extraction,
whose filter names only `BUILD` and `BUILD.bazel`; `ctx.extract` runs it whatever
the filter, so the custom name is read too. Settled by the reference.
