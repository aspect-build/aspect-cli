# Two proto files with distinct rule names in file mode

The boundary of `proto_file_mode_shared_rule_name`: the same tree with
`b.v2.proto` in place of `b.v1.proto`, so under `# gazelle:proto file` `x/`
gets `v1_proto` and `v2_proto`, one per file.
