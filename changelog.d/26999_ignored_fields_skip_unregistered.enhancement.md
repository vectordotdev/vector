Config loading no longer builds the full configuration schema validator for ignored-field diagnostics when a configuration uses a component type that has no schema, which only happens in crates embedding Vector. This removes a startup delay of a few hundred milliseconds in a debug build.

authors: gwenaskell
