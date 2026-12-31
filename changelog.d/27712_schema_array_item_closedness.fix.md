Fixed a bug in the generated configuration schema where references nested inside array
schemas (`items`, `additionalItems`, `contains`) were not considered when deciding how
`unevaluatedProperties` applies. A schema used both as a plain field and as an optional
field of a list-based component could silently stop rejecting unknown fields in the
published schema. Schema references through bare aliases are now resolved to the aliased
schema, and inlined schemas keep the constraints of both the site and the referenced
schema.
authors: lisaqvu
