# A ts_proto_library's proto sources are the strings of their list, whatever else it holds

aspect-gazelle reads both lists with Gazelle's `AttrStrings`, the strings of
any list expression. In `disabled`, where the proto language generates
nothing, the existing `proto_library`'s `srcs` list holds a name besides
`lib.proto`, which still becomes the generated `ts_proto_library`'s
`proto_srcs`. In `kept`, the `ts_proto_library` marked `# keep` lists a
name besides `lib.proto` in `proto_srcs`, and is still indexed as providing
`lib_pb`, which `use` imports.
