# Three extensions adding rules to one package, in the order the module lists

`orion_port_extension_order` with the ports declared in `MODULE.aspect` in another
order (`alpha`, `mid`, `zeta`) and run in `ORION_EXTENSIONS`' order (`zeta`, `alpha`,
`mid`) by `generate_language_order`, which replaces declaration order as the run order.
The output is the same.
