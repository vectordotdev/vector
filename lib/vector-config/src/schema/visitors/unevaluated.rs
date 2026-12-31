use std::collections::{HashMap, HashSet};

use serde_json::Value;
use tracing::debug;
use vector_config_common::schema::{
    ArrayValidation, InstanceType, Map, ObjectValidation, RootSchema, Schema, SchemaObject,
    SchemaSettings, SingleOrVec, SubschemaValidation, get_cleaned_schema_reference, visit,
    visit::{Visitor, with_resolved_schema_reference},
};

use super::scoped_visit::{
    SchemaReference, SchemaScopeStack, ScopedVisitor, visit_schema_object_scoped,
};
use crate::schema::visitors::merge::Mergeable;

/// A visitor that marks schemas as closed by disallowing unknown properties via
/// `unevaluatedProperties`.
///
/// This is the equivalent of `serde`'s `deny_unknown_fields` attribute: instead of only validating
/// the properties specified in the schema, and ignoring any properties present in the JSON
/// instance, any unevaluated properties are considered an error.
///
/// This visitor selectively marks schemas with `unevaluatedProperties: false` in order to ensure
/// that unknown properties are not allowed, but also in a way that doesn't interact incorrectly
/// with advanced subschema validation, such as `oneOf` or `allOf`, as `unevaluatedProperties`
/// cannot simply be applied to any and all schemas indiscriminately.
#[derive(Debug, Default)]
pub struct DisallowUnevaluatedPropertiesVisitor {
    scope_stack: SchemaScopeStack,
    eligible_to_flatten: HashMap<String, HashSet<SchemaReference>>,
    /// Authored `unevaluatedProperties` per definition, captured before any visit pass
    /// mutates the schema: visitor-written marking is indistinguishable from authored
    /// booleans by value, so the original state is the only source of truth.
    authored_closure: HashMap<String, Option<Schema>>,
}

impl DisallowUnevaluatedPropertiesVisitor {
    #[must_use]
    pub fn from_settings(_: &SchemaSettings) -> Self {
        Self {
            scope_stack: SchemaScopeStack::default(),
            eligible_to_flatten: HashMap::new(),
            authored_closure: HashMap::new(),
        }
    }

    /// Make the composed content's nested references eligible at the inlining site's scope,
    /// for every definition scope the composition expanded through. Only references the
    /// analysis already isolated for one of those scopes gain the site's scope: making every
    /// nested reference eligible would duplicate conflict-free dependency chains at every
    /// nesting level, and inlining a reference merges it into a site whose own weaker
    /// constraints then win over the referenced schema's.
    fn propagate_composed_eligibility(
        &mut self,
        definitions: &Map<String, Schema>,
        composed_content: &SchemaObject,
        expanded_scopes: &[String],
        site_scope: &SchemaReference,
    ) {
        let mut nested = HashSet::new();
        collect_nested_references(composed_content, &mut nested);
        let expanded_scope_references: HashSet<SchemaReference> = expanded_scopes
            .iter()
            .map(|scope| SchemaReference::from(scope.as_str()))
            .collect();
        for nested_reference in nested {
            // A nested reference may itself be an alias, and the eligibility map is keyed
            // by canonical targets.
            let canonical_reference = resolve_reference_target(definitions, &nested_reference);
            if let Some(referrers) = self.eligible_to_flatten.get_mut(&canonical_reference)
                && referrers
                    .iter()
                    .any(|referrer| expanded_scope_references.contains(referrer))
            {
                referrers.insert(site_scope.clone());
            }
        }
    }
}

/// The closure-relevant facts of an inlining site, captured before and during the
/// referent's application.
#[derive(Clone, Copy)]
struct InliningClosure {
    site_marking_is_new: bool,
    /// Neither the site nor the referent chain closes on its own.
    sides_were_open: bool,
}

impl DisallowUnevaluatedPropertiesVisitor {
    /// Complete an inlining site: visit the applied content, run the mark/unmark passes,
    /// then undo every bit of closure those passes introduced that the original schemas
    /// never declared.
    fn finish_inlined_site(
        &mut self,
        definitions: &mut Map<String, Schema>,
        schema: &mut SchemaObject,
        closure: InliningClosure,
    ) {
        let InliningClosure {
            site_marking_is_new,
            sides_were_open,
        } = closure;

        visit_schema_object_scoped(self, definitions, schema);
        unmark_and_mark_closed(definitions, schema);
        // Members the composition introduced are local copies, and their marking state
        // cannot survive either: in draft 2019-09 a member's `unevaluatedProperties: true`
        // explicitly evaluates every property for the outer schema, defeating its closure.
        // Composed sites carry a copy of the caller's own validation as a member too;
        // merged sites only carry the referent's expanded content, appended last.
        if let Some(subschemas) = schema.subschemas.as_mut()
            && let Some(all_of) = subschemas.all_of.as_mut()
        {
            // Every member is a local copy -- composed sites carry a copy of the
            // caller's own validation, merged sites carry the referent's content,
            // possibly already expanded by an earlier visit -- so all of them are
            // cleaned, independently of whether the definition still has a `$ref`.
            for member in all_of.iter_mut().filter_map(Schema::as_object_mut) {
                clear_synthesized_marking(member);
            }
        }
        // A conjunction of schemas that evaluate no property names -- enums, consts --
        // must not end up closed: the inlining introduced subschemas, but if nothing in
        // the conjunction declares properties, closure would reject instances the parent
        // accepted.
        if site_marking_is_new
            && !evaluates_property_names(definitions, schema, &mut HashSet::new())
        {
            clear_marking_state(schema);
        }
        // The synthetic conjunction alone must not close a site whose sides were both
        // open through the reference chain: the mark pass above keyed off the members
        // the composition introduced.
        if site_marking_is_new && sides_were_open {
            clear_marking_state(schema);
        }
    }
}

impl Visitor for DisallowUnevaluatedPropertiesVisitor {
    fn visit_root_schema(&mut self, root: &mut RootSchema) {
        let eligible_to_flatten = build_closed_schema_flatten_eligibility_mappings(root);
        let authored_closure = root
            .definitions
            .iter()
            .map(|(name, schema)| {
                let unevaluated = schema
                    .as_object()
                    .and_then(|object| object.object.as_ref())
                    .and_then(|object| object.unevaluated_properties.as_deref());
                (name.clone(), unevaluated.cloned())
            })
            .collect::<HashMap<_, _>>();

        debug!(
            "Found {} referents eligible for flattening: {eligible_to_flatten:?}",
            eligible_to_flatten.len(),
        );

        self.eligible_to_flatten = eligible_to_flatten;
        self.authored_closure = authored_closure;

        visit::visit_root_schema(self, root);

        // Authored closure on composed members is clobbered by unmark passes on repeat
        // visits; restore it from the snapshot in a final pass, guided by the tag the
        // composition left on each synthesized member.
        restore_composed_closure(&mut root.schema, &self.authored_closure);
        for definition in root.definitions.values_mut() {
            if let Schema::Object(object) = definition {
                restore_composed_closure(object, &self.authored_closure);
            }
        }
    }

    fn visit_schema_object(
        &mut self,
        definitions: &mut Map<String, Schema>,
        schema: &mut SchemaObject,
    ) {
        // If this schema has a schema reference, check our flattening eligibility map to figure out
        // if we need to merge it in.
        //
        // When a given schema reference (the actual target of `$ref`) is eligible for flattening in
        // a given schema (what we're currently visiting) then it means that this schema would,
        // based on its composition, lead to the schema reference either being marked or unmarked.
        //
        // We flatten the schema reference into this schema to avoid that from occurring, and we do
        // so based on whichever group of referrers -- the schemas which reference the particular
        // target schema -- is smaller, such that we do the minimum number of flattenings per target
        // schema, to keep the schema as small as we reasonably can.
        if let Some(reference) = schema.reference.as_ref() {
            let current_parent_schema_ref = self.get_current_schema_scope();
            let resolved_reference = resolve_reference_target(definitions, reference);

            if let Some(referrers) = self.eligible_to_flatten.get(&resolved_reference)
                && referrers.contains(current_parent_schema_ref)
            {
                let current_schema_ref = get_cleaned_schema_reference(reference).to_string();
                let referenced_schema = definitions
                    .get(current_schema_ref.as_str())
                    .expect("schema definition must exist");

                debug!(
                    referent = current_schema_ref,
                    referrer = current_parent_schema_ref.as_ref(),
                    "Found eligible referent/referrer mapping."
                );

                if let Schema::Object(referenced_schema) = referenced_schema {
                    debug!(
                        referent = current_schema_ref,
                        referrer = current_parent_schema_ref.as_ref(),
                        "Flattening referent into referrer."
                    );

                    // A referent that is itself a bare reference is an alias: resolve it to the
                    // ultimate target before merging, so the site carries the aliased content
                    // rather than a reference a later unmark can write through.
                    let (resolved_definition, resolved_scope, alias_metadata) =
                        resolve_alias_chain(definitions, referenced_schema, &current_schema_ref);

                    // The referent's content is composed once -- its top-level reference,
                    // if any, followed and composed away -- and everything downstream (the
                    // eligibility propagation, the site application) works from the composed
                    // content.
                    let mut composition_visited = HashSet::from([resolved_scope.clone()]);
                    let mut expanded_scopes = vec![resolved_scope.as_str().to_string()];
                    let composed_content = compose_content(
                        definitions,
                        resolved_definition,
                        &mut composition_visited,
                        &mut expanded_scopes,
                    );
                    let site_closes_standalone = closes_standalone(schema);
                    // Captured before the application: the caller's authored closure moves
                    // into a composition member, but is never the visitor's to clear.
                    let site_marking_is_new = schema
                        .object
                        .as_ref()
                        .is_none_or(|object| object.unevaluated_properties.is_none());
                    let referent_closes_standalone = closes_through_references(
                        definitions,
                        resolved_definition,
                        &resolved_scope,
                        &self.authored_closure,
                    );
                    let application = apply_referent(schema, &composed_content, &alias_metadata);
                    // Tag the referent's member with the definition it came from, like
                    // the nested synthesized members, for the final closure pass.
                    if matches!(application, ReferentApplication::Composed)
                        && let Some(subschemas) = schema.subschemas.as_mut()
                        && let Some(all_of) = subschemas.all_of.as_mut()
                        && let Some(Schema::Object(member)) = all_of.last_mut()
                    {
                        member.extensions.insert(
                            "_composed_from".to_string(),
                            Value::String(resolved_scope.clone()),
                        );
                    }

                    let site_scope = current_parent_schema_ref.clone();
                    self.propagate_composed_eligibility(
                        definitions,
                        &composed_content,
                        &expanded_scopes,
                        &site_scope,
                    );
                    // A merged site starts from the referent's content, so its closure
                    // starts from the referent's authored state: an authored `false` is a
                    // real assertion, not marking state the site's composition decides.
                    // Authored `true` is equivalent to absence and is left to the
                    // machinery, whose chain check may still deliver the target's closure.
                    if matches!(application, ReferentApplication::Merged)
                        && let Some(authored) = self
                            .authored_closure
                            .get(resolved_scope.as_str())
                            .cloned()
                            .flatten()
                            .filter(|closure| !matches!(closure, Schema::Bool(true)))
                        && let Some(object) = schema.object.as_mut()
                    {
                        object.unevaluated_properties = Some(Box::new(authored));
                    }

                    self.finish_inlined_site(
                        definitions,
                        schema,
                        InliningClosure {
                            site_marking_is_new,
                            sides_were_open: !site_closes_standalone && !referent_closes_standalone,
                        },
                    );
                    return;
                }
            }
        }

        visit_schema_object_scoped(self, definitions, schema);

        unmark_and_mark_closed(definitions, schema);
    }
}

/// Resolve a referent through its bare-alias chain to the ultimate target, collecting
/// the annotations each alias carries. Whether the referent is an alias is a property of
/// the definition, not of the merged site, which may carry the caller's own siblings.
fn resolve_alias_chain<'a>(
    definitions: &'a Map<String, Schema>,
    mut resolved_definition: &'a SchemaObject,
    initial_scope: &str,
) -> (&'a SchemaObject, String, Vec<SchemaObject>) {
    let mut resolved_scope = initial_scope.to_string();
    let mut visited = HashSet::from([initial_scope.to_string()]);
    let mut alias_metadata = Vec::new();
    while is_bare_reference(resolved_definition)
        && let Some(reference) = resolved_definition.reference.clone()
    {
        if resolved_definition.metadata.is_some() || !resolved_definition.extensions.is_empty() {
            alias_metadata.push(SchemaObject {
                metadata: resolved_definition.metadata.clone(),
                extensions: resolved_definition.extensions.clone(),
                ..SchemaObject::default()
            });
        }
        let target = get_cleaned_schema_reference(&reference).to_string();
        if !visited.insert(target.clone()) {
            break;
        }
        match definitions.get(target.as_str()) {
            Some(Schema::Object(next)) => {
                resolved_definition = next;
                resolved_scope = target;
            }
            _ => break,
        }
    }
    (resolved_definition, resolved_scope, alias_metadata)
}

/// Hoist `unevaluatedProperties` off a schema's composition subschemas and mark the schema
/// itself closed, if eligible.
fn unmark_and_mark_closed(definitions: &mut Map<String, Schema>, schema: &mut SchemaObject) {
    // See if this schema has any subschema validation: `allOf`, `oneOf`, or `anyOf`.
    //
    // If so, we ensure that none of them have `unevaluatedProperties` set at all. We do this
    // because subschema validation involves each subschema seeing the entire JSON instance, or
    // seeing a value that's unrelated: we know that some schemas in a `oneOf` won't match, and
    // that's fine, but if they're marked with `unevaluatedProperties: false`, they'll fail...
    // which is why we remove that from the subschemas themselves and hoist it up to the
    // level of the `allOf`/`oneOf`/`anyOf`, where it can apply the correct behavior.
    let mut had_relevant_subschemas = false;
    if let Some(subschema) = schema.subschemas.as_mut() {
        let subschemas = get_object_subschemas_from_parent_mut(subschema.as_mut());
        for subschema in subschemas {
            had_relevant_subschemas = true;

            unmark_or_flatten_schema(definitions, subschema);
        }
    }

    // If we encountered any subschema validation, or if this schema itself is an object schema,
    // mark the schema as closed by setting `unevaluatedProperties` to `false`.
    if had_relevant_subschemas || is_object_schema(schema) {
        mark_schema_closed(schema);
    }
}

impl ScopedVisitor for DisallowUnevaluatedPropertiesVisitor {
    fn push_schema_scope<S: Into<SchemaReference>>(&mut self, scope: S) {
        self.scope_stack.push(scope.into());
    }

    fn pop_schema_scope(&mut self) {
        self.scope_stack.pop().expect("stack was empty during pop");
    }

    fn get_current_schema_scope(&self) -> &SchemaReference {
        self.scope_stack.current().unwrap_or(&SchemaReference::Root)
    }
}

/// Neutralize boolean marking state on a schema that carries object validation. An
/// authored schema-valued `unevaluatedProperties` is a constraint on extra keys, not
/// marking state, and survives the unmark.
fn unmark_object_marking(schema: &mut SchemaObject) {
    if let Some(object) = schema.object.as_mut()
        && !matches!(
            object.unevaluated_properties.as_deref(),
            Some(Schema::Object(_))
        )
    {
        object.unevaluated_properties = Some(Box::new(Schema::Bool(true)));
    }
}

fn unmark_or_flatten_schema(definitions: &mut Map<String, Schema>, schema: &mut SchemaObject) {
    // If the schema is an object schema, we'll unset `unevaluatedProperties` directly.
    // If it isn't an object schema, we'll see if the subschema is actually a schema
    // reference, and if so, we'll make sure to unset `unevaluatedProperties` on the
    // resolved schema reference itself.
    //
    // Like the top-level schema reference logic, this ensures the schema definition is
    // updated for subsequent resolution. A schema can carry both its own object validation
    // and a reference: the reference's target then applies its closedness to the fragment's
    // undeclared fields, so both are unmarked.
    debug!("Unmarked object subschema directly.");
    unmark_object_marking(schema);
    if schema.reference.is_some() {
        with_resolved_schema_reference(definitions, schema, |definitions, schema_ref, resolved| {
            // The referenced schema may itself be a bare reference -- an alias whose target
            // carries the validation content. Unmarking the alias is a no-op (a bare reference
            // has no object validation), which would leave the target's marking in force and
            // let a composition fragment reject the fields its referrer declares, so follow the
            // chain and unmark the target.
            // Follow the chain of references, unmarking every schema along the way: a
            // definition can carry its own validation beside a reference, and the reference's
            // target then enforces its closure against the fragment's declared fields too.
            let mut targets = vec![schema_ref.to_string()];
            let mut visited = HashSet::from([schema_ref.to_string()]);
            let mut index = 0;
            while index < targets.len() {
                let current_name = targets[index].clone();
                index += 1;
                let Some(Schema::Object(current)) = definitions.get(current_name.as_str()) else {
                    continue;
                };
                if let Some(reference) = current.reference.as_ref() {
                    let next = get_cleaned_schema_reference(reference).to_string();
                    if visited.insert(next.clone()) {
                        targets.push(next);
                    }
                }
            }

            // The original referent's clone is written back by the helper, so mutate it when it
            // is the target; an alias target is a different definition and is unmarked directly.
            // The original referent's clone is written back by the helper, so unmark it
            // directly; every further target in the chain is unmarked in the map.
            if let Schema::Object(resolved) = resolved {
                debug!(
                    referent = schema_ref,
                    "Unmarked subschema by traversing schema reference."
                );

                unmark_object_marking(resolved);
            }
            for target_name in &targets {
                if target_name == schema_ref {
                    continue;
                }
                if let Some(Schema::Object(target)) = definitions.get_mut(target_name.as_str()) {
                    debug!(
                        referent = target_name,
                        "Unmarked subschema by traversing schema reference dependency."
                    );

                    unmark_object_marking(target);
                }
            }
        });
    }
}

/// A referent schema that carries the chance of being unmarking by its referrer.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct MarkableReferent {
    // Whether or not the referent would be unmarked by the referrer.
    would_unmark: bool,

    /// The referent schema.
    referent: SchemaReference,
}

impl MarkableReferent {
    fn would_unmark<R: Into<SchemaReference>>(referent: R) -> Self {
        Self {
            would_unmark: true,
            referent: referent.into(),
        }
    }

    fn would_not_unmark<R: Into<SchemaReference>>(referent: R) -> Self {
        Self {
            would_unmark: false,
            referent: referent.into(),
        }
    }

    fn with_new_referent<R: Into<SchemaReference>>(&self, new_referent: R) -> Self {
        Self {
            would_unmark: self.would_unmark,
            referent: new_referent.into(),
        }
    }
}

fn build_closed_schema_flatten_eligibility_mappings(
    root_schema: &RootSchema,
) -> HashMap<String, HashSet<SchemaReference>> {
    // For all definitions, visit _just_ the defined schema (no recursing) and build a map of child
    // definitions -> (mark eligibility, [(parent definition, would_unmark)]), such that we know
    // exactly which schemas refer to any given schema definition and if they would lead to the
    // child schema being marked as `unevaluatedProperties: false`.
    //
    // We would filter out any child definitions that aren't eligible to be marked. For the
    // remaining child schemas, we group the parent definitions by `would_unmark`, which indicates
    // whether or not the given parent definition would cause the child definition to be unmarked.
    //
    // As an example, we would expect a parent schema referring to a child schema via `allOf` to
    // unmark the child schema, while a parent schema referring to a child schema within a specific
    // property to not unmark the child schema.
    //
    // With the grouped parent definitions, take the smaller of the two groups. This represents the
    // set of parent schemas that we will indicate as needing to use a flattened version of the
    // child schema when we execute our primary visit logic.

    // Iterate over all definitions, and once more for the root schema, and generate a map of parent
    // schema -> (would_unmark, child schema).
    let mut parent_to_child = HashMap::new();
    for (definition_name, definition) in &root_schema.definitions {
        // We only care about full-fledged schemas, not boolean schemas.
        let parent_schema = match definition {
            Schema::Bool(_) => continue,
            Schema::Object(schema) => schema,
        };

        debug!("Evaluating schema definition '{definition_name}' for markability.");

        // Referents are collected from every definition, markable or not: an inlined copy is
        // visited in its definition's scope, so references nested inside a definition that
        // cannot itself be marked still need eligibility rules keyed to that scope.
        if is_markable_schema(&root_schema.definitions, parent_schema) {
            debug!("Schema definition '{definition_name}' markable. Collecting referents.");
        } else {
            debug!("Schema definition '{definition_name}' not markable. Collecting referents.");
        }

        // Collect all referents for this definition, which includes both property-based referents
        // and subschema-based referents. Property-based referents are not required to be unmarked,
        // while subschema-based referents must be unmarked.
        let mut referents = HashSet::new();
        get_referents(parent_schema, &mut referents);

        debug!(
            "Collected {} referents for '{definition_name}': {referents:?}",
            referents.len()
        );

        // Store the parent/child mapping.
        parent_to_child.insert(SchemaReference::from(definition_name), referents);
    }

    // Collect the referents from the root schema.
    let mut root_referents = HashSet::new();
    get_referents(&root_schema.schema, &mut root_referents);
    parent_to_child.insert(SchemaReference::Root, root_referents);

    // Now we build a reverse map, going from child -> parent. We'll iterate over every child
    // referent, for every parent/child entry, calculating the set of referrers, and if they would
    // require unmarking the child.
    let mut child_to_parent = HashMap::new();
    for (parent_schema_ref, child_referents) in parent_to_child {
        for child_referent in child_referents {
            // A bare reference is an alias for another definition, so a use of the alias is a
            // use of its target: record the referent against the ultimate target, or a
            // composition use would conflict with the target's other uses without either side
            // seeing it.
            let referent = resolve_reference_target(
                &root_schema.definitions,
                child_referent.referent.as_ref(),
            );
            let entry = child_to_parent.entry(referent).or_insert_with(HashSet::new);

            // Transform the child referent into a parent referent, which preserves the "would
            // unmark" value but now points to the parent instead, and add it to the list of
            // _referrers_ for the child.
            entry.insert(child_referent.with_new_referent(parent_schema_ref.clone()));
        }
    }

    let mut eligible_to_flatten = HashMap::new();
    for (child_schema_ref, referrers) in child_to_parent {
        // Don't flatten schemas which have less than two referrers.
        if referrers.len() < 2 {
            continue;
        }

        // Don't flatten targets that cannot carry object closedness and carry scalar
        // validation: there is no closedness to reconcile, and merging one into a site with
        // its own sibling constraints would let the site's constraints win over the referenced
        // schema's. A mixed object/scalar target can still carry closedness, so it stays
        // eligible.
        let child_definition_name = get_cleaned_schema_reference(&child_schema_ref).to_string();
        let child_cannot_carry_closedness = root_schema
            .definitions
            .get(child_definition_name.as_str())
            .and_then(Schema::as_object)
            .is_some_and(|schema| {
                // Closedness can arrive through the definition's own top-level reference,
                // so a target whose referenced schema is markable still carries it.
                let carries_through_reference = schema
                    .reference
                    .as_deref()
                    .map(|reference| resolve_reference_target(&root_schema.definitions, reference))
                    .and_then(|target| {
                        root_schema
                            .definitions
                            .get(get_cleaned_schema_reference(&target).to_string().as_str())
                    })
                    .and_then(Schema::as_object)
                    .is_some_and(|target| is_markable_schema(&root_schema.definitions, target));
                // An authored `unevaluatedProperties` closure counts as well: the
                // analysis runs before any visit pass mutates the schema, so the
                // definitions still carry their authored state.
                let authors_closure = schema
                    .object
                    .as_ref()
                    .and_then(|object| object.unevaluated_properties.as_deref())
                    .is_some_and(|closure| !matches!(closure, Schema::Bool(true)));
                !is_markable_schema(&root_schema.definitions, schema)
                    && !carries_through_reference
                    && !authors_closure
                    && (schema.number.is_some()
                        || schema.string.is_some()
                        || schema.array.as_ref().is_some_and(|array| {
                            array.min_items.is_some()
                                || array.max_items.is_some()
                                || array.unique_items.is_some()
                        }))
            });
        if child_cannot_carry_closedness {
            continue;
        }

        let would_unmark = referrers
            .iter()
            .filter(|r| r.would_unmark)
            .map(|r| r.referent.clone())
            .collect::<HashSet<_>>();
        let would_not_unmark = referrers
            .iter()
            .filter(|r| !r.would_unmark)
            .map(|r| r.referent.clone())
            .collect::<HashSet<_>>();

        if would_not_unmark.len() >= would_unmark.len() {
            eligible_to_flatten.insert(child_schema_ref, would_unmark);
        } else {
            eligible_to_flatten.insert(child_schema_ref, would_not_unmark);
        }
    }

    eligible_to_flatten
}

/// Determines whether a schema is eligible to be marked.
fn is_markable_schema(definitions: &Map<String, Schema>, schema: &SchemaObject) -> bool {
    // If the schema is an object schema, and does not have`additionalProperties` set, it can be
    // marked, as marking a schema with both `unevaluatedProperties`/`additionalProperties` would
    // otherwise be a logical inconsistency.
    let has_additional_properties = schema
        .object
        .as_ref()
        .and_then(|object| object.additional_properties.as_ref())
        .is_some_and(|schema| matches!(schema.as_ref(), Schema::Object(_)));

    if is_object_schema(schema) && !has_additional_properties {
        return true;
    }

    // If the schema uses subschema validation -- specifically: `allOf`, `oneOf`, or `anyOf` -- then
    // it should be marked, so long as one of the subschemas is actually an object schema.
    //
    // If we're dealing with something like a `oneOf` for `Option<T>`, we'll have two
    // subschemas: { "type": "null" } and { "$ref": "#/definitions/T" }. If the schema for `T` is,
    // say, just a scalar schema, instead of an object schema... then it wouldn't be marked, and in
    // turn, we wouldn't need to mark the schema for `Option<T>`: there's no properties at all.
    if let Some(subschema) = schema.subschemas.as_ref() {
        let subschemas = get_object_subschemas_from_parent(subschema).collect::<Vec<_>>();

        debug!("{} subschemas detected.", subschemas.len());

        let has_object_subschema = subschemas
            .iter()
            .any(|schema| is_markable_schema(definitions, schema));
        let has_referenced_object_subschema = subschemas.iter().any(|subschema| {
            subschema
                .reference
                .as_ref()
                .and_then(|reference| {
                    let reference = get_cleaned_schema_reference(reference);
                    definitions.get_key_value(reference)
                })
                .and_then(|(name, schema)| schema.as_object().map(|schema| (name, schema)))
                .is_some_and(|(name, schema)| {
                    debug!("Following schema reference '{name}' for subschema markability.");
                    is_markable_schema(definitions, schema)
                })
        });

        debug!(
            "Schema {} object subschema(s) and {} referenced subschemas.",
            if has_object_subschema {
                "has"
            } else {
                "does not have"
            },
            if has_referenced_object_subschema {
                "has"
            } else {
                "does not have"
            },
        );

        if has_object_subschema || has_referenced_object_subschema {
            return true;
        }
    }

    false
}

/// Collects all referents from the given parent schema, and inserts them to `referents`.
///
/// Property schemas from `properties`, `patternProperties`, and `additionalProperties` are checked.
/// Any such referents in a property schema are do not need to be unmarked as the "chain" between
/// parent/child is broken implicitly by the property-level scoping of the value they would be given
/// to validate.
///
/// Subschemas from `allOf`, `oneOf`, and `anyOf` are also checked. As subschema validation implies
/// that each subschema will be given the same value to validate, even if the subschema only
/// represents a slice of the parent schema, there is a link between parent/child that requires the
/// child to be unmarked so that the parent can be marked to enforce `unevaluatedProperties` at the
/// correct scope.
///
/// This function will recurse a schema object entirely, in terms of property schemas and
/// subschemas, but will not recurse through schema references.
fn get_referents(parent_schema: &SchemaObject, referents: &mut HashSet<MarkableReferent>) {
    get_referents_inner(parent_schema, referents, false);
}

/// Walk a schema's content, recording every referenced definition. `value_use` marks the
/// schema as validating a distinct sub-value -- an object property, a map value, or an
/// array element -- whose own reference therefore does not unmark its target; validation
/// siblings beside the reference are still uses, and must be recorded.
fn get_referents_inner(
    parent_schema: &SchemaObject,
    referents: &mut HashSet<MarkableReferent>,
    value_use: bool,
) {
    if let Some(reference) = parent_schema.reference.as_ref() {
        if value_use {
            referents.insert(MarkableReferent::would_not_unmark(reference));
        } else if !is_bare_reference(parent_schema) {
            // The parent's own top-level reference applies beside any validation it carries,
            // like a composition member's -- and the runtime unmark follows it -- so it is
            // classified the same way, letting the group balancing isolate the target where
            // needed. A bare reference is transparent: the canonicalized attribution to the
            // referring parent below already counts it, and recording it here as well would
            // double-weigh the parent.
            referents.insert(MarkableReferent::would_unmark(reference));
        }
    }
    if let Some(parent_object) = parent_schema.object.as_ref() {
        // For both `properties` and `patternProperties`, collect the schema reference, if any, from
        // all property schemas.
        for (_, property_schema) in parent_object
            .properties
            .iter()
            .chain(parent_object.pattern_properties.iter())
        {
            if let Some(child_schema) = property_schema.as_object() {
                get_referents_inner(child_schema, referents, true);
            }
        }

        // For `additionalProperties`, if present and defined as a schema object, collect the schema
        // reference if one is set.
        if let Some(additional_properties) = parent_object.additional_properties.as_ref()
            && let Some(child_schema) = additional_properties.as_ref().as_object()
        {
            get_referents_inner(child_schema, referents, true);
        }
    }

    if let Some(array) = parent_schema.array.as_ref() {
        // Array element schemas -- `items`, `additionalItems`, and `contains` -- validate
        // individual elements, so a reference they carry behaves like a property-level reference
        // and does not unmark its target.
        let mut element_schemas: Vec<&SchemaObject> = match array.items.as_ref() {
            Some(SingleOrVec::Single(single)) => single.as_ref().as_object().into_iter().collect(),
            Some(SingleOrVec::Vec(multiple)) => {
                multiple.iter().filter_map(Schema::as_object).collect()
            }
            None => Vec::new(),
        };
        for child_schema in array
            .additional_items
            .as_deref()
            .into_iter()
            .chain(array.contains.as_deref())
        {
            if let Some(child_schema) = child_schema.as_object() {
                element_schemas.push(child_schema);
            }
        }

        for child_schema in element_schemas {
            get_referents_inner(child_schema, referents, true);
        }
    }

    if let Some(subschema) = parent_schema.subschemas.as_ref() {
        // For `allOf`, `oneOf`, and `anyOf`, collect the schema reference, if any, from their
        // respective subschemas.
        for subschema in get_object_subschemas_from_parent(subschema) {
            if let Some(child_schema_ref) = subschema.reference.as_ref() {
                referents.insert(MarkableReferent::would_unmark(child_schema_ref));
            } else {
                get_referents_inner(subschema, referents, false);
            }
        }
    }
}

fn get_object_subschemas_from_parent(
    subschema: &SubschemaValidation,
) -> impl Iterator<Item = &SchemaObject> {
    [
        subschema.all_of.as_ref(),
        subschema.one_of.as_ref(),
        subschema.any_of.as_ref(),
    ]
    .into_iter()
    .flatten()
    .flatten()
    .filter_map(Schema::as_object)
}

fn get_object_subschemas_from_parent_mut(
    subschema: &mut SubschemaValidation,
) -> impl Iterator<Item = &mut SchemaObject> {
    [
        subschema.all_of.as_mut(),
        subschema.one_of.as_mut(),
        subschema.any_of.as_mut(),
    ]
    .into_iter()
    .flatten()
    .flatten()
    .filter_map(Schema::as_object_mut)
}

/// Whether a schema would be marked closed when visited on its own: an object schema, or
/// one carrying composition subschemas.
fn closes_standalone(schema: &SchemaObject) -> bool {
    is_object_schema(schema)
        || schema
            .subschemas
            .as_ref()
            .is_some_and(|sub| get_object_subschemas_from_parent(sub).next().is_some())
}

/// Whether a schema, or any definition its top-level reference resolves to, closes on its
/// own: closure also arrives through reference resolution, but never through the synthetic
/// members the composition itself adds.
/// Whether a schema, or any definition its top-level reference resolves to, closes on its
/// own: closure arrives through reference resolution and through authored
/// `unevaluatedProperties` assertions, but never through the synthetic members the
/// composition itself adds.
fn closes_through_references(
    definitions: &Map<String, Schema>,
    schema: &SchemaObject,
    definition: &str,
    authored_closure: &HashMap<String, Option<Schema>>,
) -> bool {
    let mut visited = HashSet::new();
    let mut name = definition.to_string();
    let mut current = schema;
    loop {
        match authored_closure.get(name.as_str()) {
            // Authored openness only overrides this hop's own inference: the reference
            // still contributes its target's constraints.
            Some(Some(Schema::Bool(true))) => {}
            // An authored closure is a real assertion, whatever the schema's type.
            Some(Some(_)) => return true,
            _ if closes_standalone(current) => return true,
            _ => {}
        }
        let Some(reference) = current.reference.as_deref() else {
            return false;
        };
        let target = resolve_reference_target(definitions, reference);
        name = get_cleaned_schema_reference(&target).to_string();
        if !visited.insert(name.clone()) {
            return false;
        }
        let Some(Schema::Object(target)) = definitions.get(name.as_str()) else {
            return false;
        };
        current = target;
    }
}

fn mark_schema_closed(schema: &mut SchemaObject) {
    // Make sure this schema doesn't also have `additionalProperties` set to a non-boolean schema,
    // as it would be a logical inconsistency to then also set `unevaluatedProperties` to `false`.
    //
    // TODO: We may want to consider dropping `additionalProperties` entirely here if it's a boolean
    // schema, as `unevaluatedProperties` would provide the equivalent behavior, and it avoids us
    // running into weird validation issues where `additionalProperties` gets used in situations it
    // can't handle, the same ones we switched to using `unevaluatedProperties` for in the first
    // place... but realistically, we don't ourselves generated boolean schemas for
    // `additionalProperties` through normal means, so it's not currently an issue that should even
    // occur.
    if let Some(Schema::Object(_)) = schema
        .object()
        .additional_properties
        .as_ref()
        .map(std::convert::AsRef::as_ref)
    {
        return;
    }

    // As well, if `unevaluatedProperties` is already set, then we don't do anything. By default,
    // the field on the Rust side will be unset, so if it's been set explicitly, that means another
    // usage of this schema requires that it not be set to `false`.
    if schema
        .object
        .as_ref()
        .and_then(|object| object.unevaluated_properties.as_ref())
        .is_some()
    {
        return;
    }

    schema.object().unevaluated_properties = Some(Box::new(Schema::Bool(false)));
}

fn schema_type_matches(
    schema: &SchemaObject,
    instance_type: InstanceType,
    allow_multiple: bool,
) -> bool {
    match schema.instance_type.as_ref() {
        Some(sov) => match sov {
            SingleOrVec::Single(inner) => inner.as_ref() == &instance_type,
            SingleOrVec::Vec(inner) => inner.contains(&instance_type) && allow_multiple,
        },
        None => false,
    }
}

/// Collect every direct schema reference reachable through a definition's own content, without
/// following the references themselves: a reference nested behind another reference is resolved
/// in that definition's own scope at visit time, so only the references the copy carries need
/// propagation to the inlining site's scope.
fn collect_nested_references(schema: &SchemaObject, references: &mut HashSet<String>) {
    if let Some(sub) = &schema.subschemas {
        let subschemas = sub
            .all_of
            .iter()
            .flatten()
            .chain(sub.any_of.iter().flatten())
            .chain(sub.one_of.iter().flatten());
        for subschema in subschemas {
            collect_from_schema(subschema, references);
        }
    }
    if let Some(array) = &schema.array {
        match array.items.as_ref() {
            Some(SingleOrVec::Single(single)) => collect_from_schema(single, references),
            Some(SingleOrVec::Vec(multiple)) => {
                for schema in multiple {
                    collect_from_schema(schema, references);
                }
            }
            None => {}
        }
        if let Some(additional_items) = array.additional_items.as_deref() {
            collect_from_schema(additional_items, references);
        }
        if let Some(contains) = array.contains.as_deref() {
            collect_from_schema(contains, references);
        }
    }
    if let Some(object) = &schema.object {
        for property in object
            .properties
            .values()
            .chain(object.pattern_properties.values())
        {
            collect_from_schema(property, references);
        }
        if let Some(additional_properties) = object.additional_properties.as_deref() {
            collect_from_schema(additional_properties, references);
        }
    }
}

fn collect_from_schema(schema: &Schema, references: &mut HashSet<String>) {
    let Some(schema) = schema.as_object() else {
        return;
    };
    // Validation siblings beside a reference are carried by the copy too, so their
    // references reach the inlining site and need its scope, like the direct one.
    if let Some(reference) = schema.reference.as_ref() {
        references.insert(reference.clone());
    }
    collect_nested_references(schema, references);
}

/// Collect the caller's own validation into a conjunction member. `unevaluatedItems` and a
/// schema-valued `unevaluatedProperties` stay beside the conjunction -- on a member they
/// could no longer see the items and properties the referent's member evaluates -- and
/// the wildcard description rides with the member that comes to own `additionalProperties`.
/// Spec validation keywords riding in extensions move with the validation they govern;
/// annotation extensions stay on the site for consumers to resolve.
fn take_site_member(
    schema: &mut SchemaObject,
    site_extensions: &mut Map<String, Value>,
) -> SchemaObject {
    let unevaluated_items = schema
        .array
        .as_mut()
        .and_then(|array| array.unevaluated_items.take());
    let unevaluated_properties = schema.object.as_mut().and_then(|object| {
        // Authored openness (`true`) stays beside the conjunction as well: on a member
        // the unmark pass would consume it and the wrapper would end up closed.
        matches!(
            object.unevaluated_properties.as_deref(),
            Some(Schema::Object(_) | Schema::Bool(true))
        )
        .then(|| object.unevaluated_properties.take())
        .flatten()
    });
    let mut site_member = SchemaObject {
        instance_type: schema.instance_type.take(),
        format: schema.format.take(),
        enum_values: schema.enum_values.take(),
        const_value: schema.const_value.take(),
        number: schema.number.take(),
        string: schema.string.take(),
        array: schema
            .array
            .take()
            .filter(|array| **array != ArrayValidation::default()),
        object: schema.object.take().filter(|object| {
            unevaluated_properties.is_none() || **object != ObjectValidation::default()
        }),
        ..SchemaObject::default()
    };
    // The docs resolver requires the wildcard description on the schema that owns
    // `additionalProperties` -- the member, once the site's validation moves there.
    if let Some(description) = site_extensions
        .get("_metadata")
        .and_then(|metadata| metadata.get("docs::additional_props_description"))
    {
        site_member.extensions.insert(
            "_metadata".to_string(),
            serde_json::json!({ "docs::additional_props_description": description }),
        );
    }
    if let Some(unevaluated_items) = unevaluated_items {
        schema.array().unevaluated_items = Some(unevaluated_items);
    }
    if let Some(unevaluated_properties) = unevaluated_properties {
        schema.object().unevaluated_properties = Some(unevaluated_properties);
    }
    for key in EXTENSION_VALIDATION_KEYS {
        if let Some(value) = site_extensions.remove(key) {
            site_member.extensions.insert(key.to_string(), value);
        }
    }
    site_member
}

/// Apply a (alias-resolved) referent to the inlining site. A site with validation content of
/// its own gets the referent composed alongside as a conjunction member -- a merge would give
/// the site precedence and drop the referent's constraints, references, and item forms -- while
/// a bare site merges, having nothing to override. Annotations never pass through the
/// asserting merge: the site's are taken out beforehand and re-applied last, the alias's after
/// the referent's, so precedence is site over alias over referent wherever shapes collide.
/// How the referent was applied to the site.
#[derive(Clone, Copy)]
enum ReferentApplication {
    Composed,
    Merged,
}

fn apply_referent(
    schema: &mut SchemaObject,
    composed_content: &SchemaObject,
    alias_metadata: &[SchemaObject],
) -> ReferentApplication {
    // Typed metadata layers in decreasing precedence: the site keeps its own fields, the
    // alias's fill the remaining gaps, and the referent's fill what is left.
    for alias_schema in alias_metadata {
        let carrier = SchemaObject {
            metadata: alias_schema.metadata.clone(),
            ..SchemaObject::default()
        };
        schema.merge(&carrier);
    }
    let referent_carrier = SchemaObject {
        metadata: composed_content.metadata.clone(),
        ..SchemaObject::default()
    };
    schema.merge(&referent_carrier);

    let validation_content = has_validation_content(schema);
    let mut site_extensions = std::mem::take(&mut schema.extensions);

    let application = if validation_content {
        schema.reference = None;
        // Everything the site itself declares joins the conjunction as a member too: a
        // schema cannot be extended "from the outside" by `allOf`, and consumers that
        // resolve only the members would otherwise drop the site's own fields.
        // `unevaluatedItems` and a schema-valued `unevaluatedProperties` must stay
        // beside the conjunction: on a member they can no longer see the items and
        // properties the referent's schema evaluates.
        let site_member = take_site_member(schema, &mut site_extensions);
        let site_default = schema
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.default.clone());
        let referent_default = composed_content
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.default.clone());
        let site_overrides_default = site_default.is_some() && site_default != referent_default;
        let all_of = schema.subschemas().all_of.get_or_insert_with(Vec::new);
        if has_validation_content(&site_member) {
            all_of.insert(0, Schema::Object(site_member));
        }
        // The referent's spec validation keywords govern their owning subschema --
        // minContains constrains the `contains` it accompanies -- so they stay on the
        // member and are not hoisted onto the caller's own `contains`. Its default is
        // dropped only when the site's own overrides it: members resolve independently
        // in the docs pipeline, so a shadowed default would document stale values, but
        // an inherited one must survive for consumers that keep only the members.
        let mut member = composed_content.clone();
        if site_overrides_default {
            // The wrapper carries the effective default, but consumers that keep only
            // the members lose it: a real value moves onto the member too, while an
            // explicit null default suppresses the referent's entirely.
            if let Some(default) = site_default.filter(|value| !value.is_null()) {
                member.metadata().default = Some(default);
            } else if let Some(metadata) = member.metadata.as_mut() {
                metadata.default = None;
            }
        }
        all_of.push(Schema::Object(member));
        ReferentApplication::Composed
    } else {
        schema.reference = None;
        schema.merge(composed_content);
        // Drop any marking state inherited from the definition -- an earlier use's unmark
        // writes through to it -- so the site's own composition decides.
        clear_marking_state(schema);
        ReferentApplication::Merged
    };

    // Annotations layer in increasing precedence order: the referent's, the alias's, the
    // site's. In the composed branch the referent's validation-carrying keywords are left
    // on the member instead.
    let referent_extensions = match &application {
        ReferentApplication::Composed => {
            let mut extensions = composed_content.extensions.clone();
            for key in EXTENSION_VALIDATION_KEYS {
                extensions.remove(key);
            }
            extensions
        }
        ReferentApplication::Merged => composed_content.extensions.clone(),
    };
    overlay_annotations(&mut schema.extensions, &referent_extensions);
    // Overlay the aliases innermost-first so the outermost -- nearest the site -- wins on
    // conflicting keys.
    for alias_schema in alias_metadata.iter().rev() {
        overlay_annotations(&mut schema.extensions, &alias_schema.extensions);
    }
    overlay_annotations(&mut schema.extensions, &site_extensions);
    application
}

/// Restore authored `unevaluatedProperties` on every member tagged by the composition,
/// then remove the tag. Marking passes overwrite authored booleans, and repeat visits
/// clobber any earlier restoration, so the pre-visit snapshot is applied once at the
/// end, over the whole tree.
fn restore_composed_closure(
    schema: &mut SchemaObject,
    authored_closure: &HashMap<String, Option<Schema>>,
) {
    if let Some(Value::String(name)) = schema.extensions.remove("_composed_from")
        && let Some(authored) = authored_closure
            .get(name.as_str())
            .cloned()
            .flatten()
            .filter(|closure| !matches!(closure, Schema::Bool(true)))
    {
        schema.object().unevaluated_properties = Some(Box::new(authored));
    }
    if let Some(subschemas) = schema.subschemas.as_mut() {
        for member in subschemas
            .all_of
            .iter_mut()
            .flatten()
            .chain(subschemas.any_of.iter_mut().flatten())
            .chain(subschemas.one_of.iter_mut().flatten())
        {
            restore_composed_schema(member, authored_closure);
        }
        for boxed in [
            &mut subschemas.not,
            &mut subschemas.if_schema,
            &mut subschemas.then_schema,
            &mut subschemas.else_schema,
        ]
        .into_iter()
        .flatten()
        {
            restore_composed_schema(boxed, authored_closure);
        }
    }
    if let Some(array) = schema.array.as_mut() {
        match array.items.as_mut() {
            Some(SingleOrVec::Single(single)) => {
                restore_composed_schema(single, authored_closure);
            }
            Some(SingleOrVec::Vec(multiple)) => {
                for schema in multiple {
                    restore_composed_schema(schema, authored_closure);
                }
            }
            None => {}
        }
        if let Some(additional_items) = array.additional_items.as_deref_mut() {
            restore_composed_schema(additional_items, authored_closure);
        }
        if let Some(contains) = array.contains.as_deref_mut() {
            restore_composed_schema(contains, authored_closure);
        }
    }
    if let Some(object) = schema.object.as_mut() {
        for property in object
            .properties
            .values_mut()
            .chain(object.pattern_properties.values_mut())
        {
            restore_composed_schema(property, authored_closure);
        }
        if let Some(additional_properties) = object.additional_properties.as_deref_mut() {
            restore_composed_schema(additional_properties, authored_closure);
        }
        if let Some(property_names) = object.property_names.as_deref_mut() {
            restore_composed_schema(property_names, authored_closure);
        }
    }
}

fn restore_composed_schema(
    schema: &mut Schema,
    authored_closure: &HashMap<String, Option<Schema>>,
) {
    if let Schema::Object(object) = schema {
        restore_composed_closure(object, authored_closure);
    }
}

/// Clone a definition's content for composition: marking state reset, and a top-level
/// reference followed -- through bare aliases -- to the content it points at, which is
/// composed beside the siblings instead of left as a live reference.
fn compose_content(
    definitions: &Map<String, Schema>,
    definition: &SchemaObject,
    visited: &mut HashSet<String>,
    expanded_scopes: &mut Vec<String>,
) -> SchemaObject {
    let mut content = definition.clone();
    clear_marking_state(&mut content);
    let Some(reference) = content.reference.clone() else {
        return content;
    };
    let mut name = get_cleaned_schema_reference(&reference).to_string();
    if !visited.insert(name.clone()) {
        return content;
    }
    expanded_scopes.push(name.clone());
    // The aliases followed on the way to the target carry annotations of their own; the
    // composed content inherits them, innermost first so the outermost wins on conflicts.
    let mut alias_annotations: Vec<SchemaObject> = Vec::new();
    let mut resolved = None;
    while let Some(Schema::Object(target)) = definitions.get(name.as_str()) {
        if is_bare_reference(target)
            && let Some(next) = target.reference.clone()
        {
            if target.metadata.is_some() || !target.extensions.is_empty() {
                alias_annotations.push(SchemaObject {
                    metadata: target.metadata.clone(),
                    extensions: target.extensions.clone(),
                    ..SchemaObject::default()
                });
            }
            let next = get_cleaned_schema_reference(&next).to_string();
            if !visited.insert(next.clone()) {
                break;
            }
            name = next;
            continue;
        }
        // The resolved target's content joins the composition under its own scope, so
        // eligibility recorded there propagates to the inlining site.
        expanded_scopes.push(name.clone());
        resolved = Some(target);
        break;
    }
    let Some(resolved) = resolved else {
        return content;
    };
    // Carriers merge with destination precedence, so the outermost alias applies first; the
    // source-wins extension overlay runs innermost-first for the same outcome, with the
    // composed definition's own keys re-applied last so no alias overwrites them.
    for alias_schema in &alias_annotations {
        let carrier = SchemaObject {
            metadata: alias_schema.metadata.clone(),
            ..SchemaObject::default()
        };
        content.merge(&carrier);
    }
    let content_extensions = std::mem::take(&mut content.extensions);
    for alias_schema in alias_annotations.iter().rev() {
        overlay_annotations(&mut content.extensions, &alias_schema.extensions);
    }
    overlay_annotations(&mut content.extensions, &content_extensions);
    content.reference = None;
    // The inlined target's annotations layer beneath the composed schema's own: the
    // reference's documentation follows the content it pointed at, and consumers read it
    // from the wrapper, not from the members.
    let resolved_carrier = SchemaObject {
        metadata: resolved.metadata.clone().map(|mut metadata| {
            // Keep the target's identifier on its own schema resource: an `$id` on the
            // wrapper would rebase sibling `$ref` resolution against it.
            metadata.id = None;
            metadata
        }),
        ..SchemaObject::default()
    };
    content.merge(&resolved_carrier);
    // The target's annotation extensions layer beneath the composed schema's own, the
    // same precedence the alias carriers use; validation keywords stay on the member
    // that owns the validation they govern.
    let content_extensions = std::mem::take(&mut content.extensions);
    let mut resolved_extensions = resolved.extensions.clone();
    for key in EXTENSION_VALIDATION_KEYS {
        resolved_extensions.remove(key);
    }
    overlay_annotations(&mut content.extensions, &resolved_extensions);
    overlay_annotations(&mut content.extensions, &content_extensions);
    // Tag the member with the definition its content came from: authored closure is
    // restored from the pre-visit snapshot in a final pass, which repeat visits'
    // marking passes cannot clobber.
    let mut nested = compose_content(definitions, resolved, visited, expanded_scopes);
    nested
        .extensions
        .insert("_composed_from".to_string(), Value::String(name.clone()));
    content
        .subschemas()
        .all_of
        .get_or_insert_with(Vec::new)
        .push(Schema::Object(nested));
    content
}

/// Clear boolean marking on a conjunction member and on every nested conjunction member
/// the composition synthesized, leaving authored schema-valued assertions and closures on
/// property-level subschemas in place.
fn clear_synthesized_marking(member: &mut SchemaObject) {
    clear_marking_state(member);
    if let Some(subschemas) = member.subschemas.as_mut()
        && let Some(all_of) = subschemas.all_of.as_mut()
    {
        for nested in all_of.iter_mut().filter_map(Schema::as_object_mut) {
            clear_synthesized_marking(nested);
        }
    }
}

/// Clear boolean `unevaluatedProperties` marking state -- whether inherited from the
/// definition or just applied by the mark pass -- keeping a schema-valued assertion: it is
/// an author's constraint on extra keys, not state written by the mark/unmark passes.
fn clear_marking_state(schema: &mut SchemaObject) {
    if let Some(object) = schema.object.as_mut()
        && !matches!(
            object.unevaluated_properties.as_deref(),
            Some(Schema::Object(_))
        )
    {
        object.unevaluated_properties = None;
    }
}

/// Spec validation keywords the typed model does not carry; they ride in extensions and
/// constrain their owning schema, so a schema carrying any of them is not bare.
const EXTENSION_VALIDATION_KEYS: [&str; 4] = [
    "minContains",
    "maxContains",
    "dependentRequired",
    "dependentSchemas",
];

/// Whether a schema carries validation content of its own -- anything a merge into it would
/// override. Annotations (metadata, extensions) are not validation content.
fn has_validation_content(schema: &SchemaObject) -> bool {
    if EXTENSION_VALIDATION_KEYS
        .iter()
        .any(|key| schema.extensions.contains_key(*key))
    {
        return true;
    }
    schema.instance_type.is_some()
        || schema.format.is_some()
        || schema.enum_values.is_some()
        || schema.const_value.is_some()
        || schema.subschemas.is_some()
        || schema.number.is_some()
        || schema.string.is_some()
        || schema.array.is_some()
        || schema.object.is_some()
}

/// Whether a schema or any of its conjunction members evaluates property names -- declaring
/// properties, pattern properties, an additional-properties schema, or being a markable object
/// schema. `is_markable_schema` alone under-closes map-typed and untyped-property members,
/// whose property evaluation is real.
fn evaluates_property_names(
    definitions: &Map<String, Schema>,
    schema: &SchemaObject,
    visited: &mut HashSet<String>,
) -> bool {
    let declares_names = |object: &vector_config_common::schema::ObjectValidation| {
        !object.properties.is_empty() || !object.pattern_properties.is_empty()
    };
    if schema
        .object
        .as_ref()
        .is_some_and(|object| declares_names(object) || object.additional_properties.is_some())
    {
        return true;
    }
    if is_object_schema(schema) {
        return true;
    }
    // A member that is a bare reference evaluates names when its target does.
    if let Some(reference) = schema.reference.as_deref() {
        let target_name = get_cleaned_schema_reference(reference).to_string();
        if visited.insert(target_name.clone())
            && let Some(Schema::Object(target)) = definitions.get(target_name.as_str())
            && evaluates_property_names(definitions, target, visited)
        {
            return true;
        }
    }
    schema.subschemas.as_ref().is_some_and(|subschemas| {
        subschemas
            .all_of
            .iter()
            .flatten()
            .chain(subschemas.any_of.iter().flatten())
            .chain(subschemas.one_of.iter().flatten())
            .filter_map(Schema::as_object)
            .any(|member| evaluates_property_names(definitions, member, visited))
    })
}

/// Overlay annotations onto a destination map: the source's keys apply, and where both sides
/// carry a key the values merge recursively when both are objects -- combining non-conflicting
/// attributes -- while differently shaped values take the source's, which is what asserting
/// `Value::merge` would reject.
fn overlay_annotations(destination: &mut Map<String, Value>, source: &Map<String, Value>) {
    for (key, value) in source {
        match destination.get_mut(key) {
            None => {
                destination.insert(key.clone(), value.clone());
            }
            Some(destination_value) => overlay_annotation_values(destination_value, value),
        }
    }
}

fn overlay_annotation_values(destination: &mut Value, source: &Value) {
    match (&mut *destination, source) {
        (Value::Object(destination_map), Value::Object(source_map)) => {
            for (key, value) in source_map {
                match destination_map.get_mut(key) {
                    None => {
                        destination_map.insert(key.clone(), value.clone());
                    }
                    Some(destination_value) => overlay_annotation_values(destination_value, value),
                }
            }
        }
        (destination, source) => {
            *destination = source.clone();
        }
    }
}

/// Follow a chain of bare references to the ultimate target, returning the target's reference
/// string in the same `#/definitions/...` form. An ordinary (non-alias) reference is returned as
/// itself.
fn resolve_reference_target(definitions: &Map<String, Schema>, reference: &str) -> String {
    let mut target = reference.to_string();
    let mut visited = HashSet::from([target.clone()]);
    while let Some(Schema::Object(schema)) = definitions.get(get_cleaned_schema_reference(&target))
    {
        if !is_bare_reference(schema) {
            break;
        }
        let Some(next) = schema.reference.clone() else {
            break;
        };
        if !visited.insert(next.clone()) {
            break;
        }
        target = next;
    }
    target
}

/// A `{$ref: ...}` with no validation content of its own. Annotation metadata may ride along,
/// since it does not affect validation.
fn is_bare_reference(schema: &SchemaObject) -> bool {
    schema.reference.is_some() && !has_validation_content(schema)
}

fn is_object_schema(schema: &SchemaObject) -> bool {
    schema_type_matches(schema, InstanceType::Object, true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vector_config_common::schema::visit::Visitor;

    use super::DisallowUnevaluatedPropertiesVisitor;
    use crate::schema::visitors::test::{as_schema, assert_schemas_eq};

    fn composition_member(
        schema: &vector_config_common::schema::SchemaObject,
    ) -> &vector_config_common::schema::SchemaObject {
        schema
            .subschemas
            .as_ref()
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.last())
            .and_then(vector_config_common::schema::Schema::as_object)
            .expect("the target's content should be composed alongside the site")
    }

    fn site_member(
        schema: &vector_config_common::schema::SchemaObject,
    ) -> Option<&vector_config_common::schema::SchemaObject> {
        schema
            .subschemas
            .as_ref()
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.first())
            .and_then(vector_config_common::schema::Schema::as_object)
    }

    #[test]
    fn basic_object_schema() {
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a": { "type": "string" }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let expected_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a": { "type": "string" }
            },
            "unevaluatedProperties": false
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn basic_object_schema_through_ref() {
        let mut actual_schema = as_schema(json!({
            "$ref": "#/definitions/simple",
            "definitions": {
                "simple": {
                    "type": "object",
                    "properties": {
                        "a": { "type": "string" }
                    }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let expected_schema = as_schema(json!({
            "$ref": "#/definitions/simple",
            "definitions": {
                "simple": {
                    "type": "object",
                    "properties": {
                        "a": { "type": "string" }
                    },
                    "unevaluatedProperties": false
                }
            }
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn all_of_with_basic_object_schemas() {
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "allOf": [{
                "type": "object",
                "properties": {
                    "a": { "type": "string" }
                }
            },
            {
                "type": "object",
                "properties": {
                    "b": { "type": "string" }
                }
            }]
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let expected_schema = as_schema(json!({
            "type": "object",
            "allOf": [{
                "type": "object",
                "properties": {
                    "a": { "type": "string" }
                }
            },
            {
                "type": "object",
                "properties": {
                    "b": { "type": "string" }
                }
            }],
            "unevaluatedProperties": false
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn one_of_with_basic_object_schemas() {
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "oneOf": [{
                "type": "object",
                "properties": {
                    "a": { "type": "string" }
                }
            },
            {
                "type": "object",
                "properties": {
                    "b": { "type": "string" }
                }
            }]
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let expected_schema = as_schema(json!({
            "type": "object",
            "oneOf": [{
                "type": "object",
                "properties": {
                    "a": { "type": "string" }
                }
            },
            {
                "type": "object",
                "properties": {
                    "b": { "type": "string" }
                }
            }],
            "unevaluatedProperties": false
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn any_of_with_basic_object_schemas() {
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "anyOf": [{
                "type": "object",
                "properties": {
                    "a": { "type": "string" }
                }
            },
            {
                "type": "object",
                "properties": {
                    "b": { "type": "string" }
                }
            }]
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let expected_schema = as_schema(json!({
            "type": "object",
            "anyOf": [{
                "type": "object",
                "properties": {
                    "a": { "type": "string" }
                }
            },
            {
                "type": "object",
                "properties": {
                    "b": { "type": "string" }
                }
            }],
            "unevaluatedProperties": false
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn ignores_object_schema_with_non_boolean_additional_properties() {
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a": { "type": "string" }
            },
            "additionalProperties": { "type": "number" }
        }));
        let expected_schema = actual_schema.clone();

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn object_schema_with_boolean_additional_properties() {
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a": { "type": "string" }
            },
            "additionalProperties": false
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let expected_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a": { "type": "string" }
            },
            "additionalProperties": false,
            "unevaluatedProperties": false
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn all_of_with_object_props_using_schema_refs() {
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "allOf": [{
                "type": "object",
                "properties": {
                    "a": { "$ref": "#/definitions/subschema" }
                }
            },
            {
                "type": "object",
                "properties": {
                    "aa": {
                        "type": "object",
                        "properties": {
                            "a": { "$ref": "#/definitions/subschema" }
                        }
                    }
                }
            }],
            "definitions": {
                "subschema": {
                    "type": "object",
                    "properties": {
                        "f": { "type": "string" }
                    }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let expected_schema = as_schema(json!({
            "type": "object",
            "allOf": [{
                "type": "object",
                "properties": {
                    "a": { "$ref": "#/definitions/subschema" }
                }
            },
            {
                "type": "object",
                "properties": {
                    "aa": {
                        "type": "object",
                        "properties": {
                            "a": { "$ref": "#/definitions/subschema" }
                        },
                        "unevaluatedProperties": false
                    }
                }
            }],
            "definitions": {
                "subschema": {
                    "type": "object",
                    "properties": {
                        "f": { "type": "string" }
                    },
                    "unevaluatedProperties": false
                }
            },
            "unevaluatedProperties": false
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn conflicting_schema_usages_get_duplicated_and_flattened() {
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "acks": { "$ref": "#/definitions/acks" },
                "custom_acks": { "$ref": "#/definitions/custom_acks" }
            },
            "definitions": {
                "custom_acks": {
                    "allOf": [{ "type": "object", "properties": { "ack_count": { "type": "number" } } },
                              { "$ref": "#/definitions/acks" }]
                },
                "acks": { "type": "object", "properties": { "enabled": { "type": "boolean" } } }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let expected_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "acks": { "$ref": "#/definitions/acks" },
                "custom_acks": { "$ref": "#/definitions/custom_acks" }
            },
            "definitions": {
                "custom_acks": {
                    "allOf": [
                        { "type": "object", "properties": { "ack_count": { "type": "number" } } },
                        { "type": "object", "properties": { "enabled": { "type": "boolean" } } }
                    ],
                    "unevaluatedProperties": false
                },
                "acks": {
                    "type": "object",
                    "properties": { "enabled": { "type": "boolean" } },
                    "unevaluatedProperties": false
                }
            },
            "unevaluatedProperties": false
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn multiple_mark_unmark_references_flattened_efficiently() {
        // This tests that if, for example, one schema reference would be marked and unmarked by
        // multiple referrers, the referrers we choose to flatten the reference on are in the
        // smaller group (i.e. we do as few flattenings as possible).

        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a": { "$ref": "#/definitions/a" },
                "b": { "$ref": "#/definitions/b" },
                "c": { "$ref": "#/definitions/c" },
                "one": { "$ref": "#/definitions/one" },
                "two": { "$ref": "#/definitions/two" }
            },
            "definitions": {
                "one": {
                    "allOf": [{ "$ref": "#/definitions/c" }]
                },
                "two": {
                    "allOf": [{ "$ref": "#/definitions/b" }, { "$ref": "#/definitions/c" }]
                },
                "a": {
                    "type": "object",
                    "properties": { "a": { "type": "boolean" } }
                },
                "b": {
                    "type": "object",
                    "properties": { "b": { "type": "boolean" } }
                },
                "c": {
                    "type": "object",
                    "properties": { "c": { "type": "boolean" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        // Expectations:
        // - Schema A is only referenced in an object property, so it's marked normally.
        // - Schema B is referenced twice -- once as an object property and once in a subschema --
        //   so since we prioritize flattening usages that would unmark a schema when the
        //   would-unmark/would-not-unmark counts are equal, schema B is only flattened for the
        //   subschema usage.
        // - Schema C is referenced three times -- once as an object property and twice in a
        //   subschema -- so since there's more would-unmark usages than would-not-unmark usages, we
        //   flatten the smallest group of usages, which is the would-not-unmark group aka object
        //   properties.
        let expected_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a": { "$ref": "#/definitions/a" },
                "b": { "$ref": "#/definitions/b" },
                "c": {
                    "type": "object",
                    "properties": { "c": { "type": "boolean" } },
                    "unevaluatedProperties": false
                },
                "one": { "$ref": "#/definitions/one" },
                "two": { "$ref": "#/definitions/two" }
            },
            "definitions": {
                "one": {
                    "allOf": [{ "$ref": "#/definitions/c" }],
                    "unevaluatedProperties": false
                },
                "two": {
                    "allOf": [
                        {
                            "type": "object",
                            "properties": { "b": { "type": "boolean" } }
                        },
                        { "$ref": "#/definitions/c" }
                    ],
                    "unevaluatedProperties": false
                },
                "a": {
                    "type": "object",
                    "properties": { "a": { "type": "boolean" } },
                    "unevaluatedProperties": false
                },
                "b": {
                    "type": "object",
                    "properties": { "b": { "type": "boolean" } },
                    "unevaluatedProperties": false
                },
                "c": {
                    "type": "object",
                    "properties": { "c": { "type": "boolean" } }
                }
            },
            "unevaluatedProperties": false
        }));

        assert_schemas_eq(expected_schema, actual_schema);
    }

    #[test]
    fn optional_reference_in_array_items_does_not_unmark_shared_definition() {
        use vector_config_common::schema::Schema;

        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "sinks": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/sink" }
                },
                "sources": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "credential": {
                                "oneOf": [
                                    { "type": "null" },
                                    { "$ref": "#/definitions/credential" }
                                ]
                            }
                        }
                    }
                }
            },
            "definitions": {
                "credential": {
                    "oneOf": [
                        { "type": "object", "properties": { "kind": { "const": "certificate" } } },
                        { "type": "object", "properties": { "kind": { "const": "secret" } } }
                    ]
                },
                "sink": {
                    "type": "object",
                    "properties": {
                        "credential": { "$ref": "#/definitions/credential" }
                    }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        // `credential` is used both as a required property of `sink` and as an optional `oneOf`
        // variant within `sources` array items. Before array items were analyzed, only the
        // optional use was visible, and its `oneOf` unmarked the shared definition, silently
        // dropping `deny_unknown_fields` from every use of it.
        let Schema::Object(credential) = actual_schema
            .definitions
            .get("credential")
            .expect("credential definition should exist")
        else {
            panic!("credential definition should be a schema object");
        };
        let unevaluated_properties = credential
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn flattening_a_definition_preserves_nested_scope_eligibility() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `b` is referenced from the root both as an array item and through an `allOf`, so once
        // array items are analyzed it is flattened at both sites. The inlined copy still
        // references `c` -- in its own `allOf` and as a property -- and those references'
        // eligibility is keyed to `b`'s scope, not the inlining site's. Visiting the copy in the
        // site's scope leaves the property reference unflattened pointing at a definition the
        // `allOf` unmarked, silently dropping `deny_unknown_fields` from it.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "list": { "type": "array", "items": { "$ref": "#/definitions/b" } },
                "wrapper": { "allOf": [{ "$ref": "#/definitions/b" }] }
            },
            "definitions": {
                "c": { "type": "object", "properties": { "key": { "type": "string" } } },
                "b": {
                    "type": "object",
                    "allOf": [{ "$ref": "#/definitions/c" }],
                    "properties": { "c": { "$ref": "#/definitions/c" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(wrapper) = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("wrapper"))
            .expect("wrapper property should exist")
        else {
            panic!("wrapper property should be a schema object");
        };
        let Schema::Object(inlined_b) = wrapper
            .subschemas
            .as_ref()
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.first())
            .expect("wrapper allOf member should exist")
        else {
            panic!("the inlined definition should be a schema object");
        };
        let Schema::Object(nested_c) = inlined_b
            .object
            .as_ref()
            .and_then(|object| object.properties.get("c"))
            .expect("the inlined definition keeps its c property")
        else {
            panic!("the nested c property should be a schema object");
        };
        let unevaluated_properties = nested_c
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn inlining_does_not_inherit_an_earlier_use_unmarking() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `first` references B, which embeds A in `allOf`; `second` references A directly. Both
        // types also have an optional use, so both are eligible for root-scope inlining. Visiting
        // `first` inlines B and its embedded A reference unmarks the shared A definition; when
        // `second` is inlined from that definition, the copy must not inherit the unmarked state
        // or the plain A property silently stops rejecting unknown fields.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "first": { "$ref": "#/definitions/B" },
                "second": { "$ref": "#/definitions/A" },
                "first_optional": {
                    "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }]
                },
                "second_optional": {
                    "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }]
                }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": {
                    "type": "object",
                    "allOf": [{ "$ref": "#/definitions/A" }]
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(plain_a) = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("second"))
            .expect("the second property should exist")
        else {
            panic!("the second property should be a schema object");
        };
        let unevaluated_properties = plain_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn inlined_array_definitions_keep_nested_property_uses_closed() {
        use vector_config_common::schema::{Schema, SingleOrVec, visit::Visitor as _};

        // `B` is an array definition whose item references `A` both through `allOf` and as a
        // normal property, with plain and optional uses of both types at the root. `B` cannot
        // itself be marked, but an inlined copy is still visited in `B`'s scope, so its nested
        // references need eligibility rules keyed to that scope or the item's `allOf` unmarks
        // the shared `A` and the item's property stops rejecting unknown fields.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A" },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": { "$ref": "#/definitions/B" }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "allOf": [{ "$ref": "#/definitions/A" }],
                        "properties": { "a": { "$ref": "#/definitions/A" } }
                    }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(inlined_b) = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .expect("the b_plain property should exist")
        else {
            panic!("the b_plain property should be a schema object");
        };
        let item = inlined_b
            .array
            .as_ref()
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the inlined items schema should exist");
        let Schema::Object(item_a) = item
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a"))
            .expect("the item's a property should exist")
        else {
            panic!("the item's a property should be a schema object");
        };
        let unevaluated_properties = item_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn alias_referents_inline_the_aliased_definition() {
        use vector_config_common::schema::{Schema, SingleOrVec, visit::Visitor as _};

        // `B` is a bare reference to `A`, used both as array items and optionally. Once array
        // items make `B` eligible for root-scope inlining, merging the alias verbatim would leave
        // the sites holding a reference to `A` that the optional branch's unmark writes through
        // to, opening `A` for the array elements.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/B" }
                }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "$ref": "#/definitions/A" }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let inlined = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the inlined items schema should exist");
        let unevaluated_properties = inlined
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn alias_expansion_keeps_the_resolved_target_scope() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `B` is an alias for `A`, and `A` embeds `C` in `allOf` while also using it as a
        // property. When the alias is expanded, the inlined copy carries `A`'s content, so it
        // must be visited in `A`'s scope: `A`'s nested references have eligibility rules keyed to
        // that scope, not the alias's.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": { "$ref": "#/definitions/B" }
            },
            "definitions": {
                "C": { "type": "object", "properties": { "key": { "type": "string" } } },
                "A": {
                    "type": "object",
                    "allOf": [{ "$ref": "#/definitions/C" }],
                    "properties": { "c": { "$ref": "#/definitions/C" } }
                },
                "B": { "$ref": "#/definitions/A" }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(inlined_a) = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .expect("the b_plain property should exist")
        else {
            panic!("the b_plain property should be a schema object");
        };
        let Schema::Object(property_c) = inlined_a
            .object
            .as_ref()
            .and_then(|object| object.properties.get("c"))
            .expect("the inlined c property should exist")
        else {
            panic!("the inlined c property should be a schema object");
        };
        let unevaluated_properties = property_c
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn aliases_with_annotation_metadata_still_resolve() {
        use vector_config_common::schema::{Schema, SingleOrVec, visit::Visitor as _};

        // Annotation metadata on an alias does not affect validation, so the alias still has to
        // be resolved: leaving the site a reference would let a later unmark write through.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/B" }
                }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": {
                    "$ref": "#/definitions/A",
                    "title": "alias of A",
                    "_metadata": { "docs": { "hidden": true } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let inlined = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the inlined items schema should exist");
        let unevaluated_properties = inlined
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
        let alias_title = inlined
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.title.clone());
        assert_eq!(alias_title.as_deref(), Some("alias of A"));
        assert!(
            inlined.extensions.contains_key("_metadata"),
            "the alias's custom extensions should survive the resolution"
        );
    }

    #[test]
    fn alias_targets_stay_closed_without_mixed_alias_uses() {
        use vector_config_common::schema::{Schema, SingleOrVec, visit::Visitor as _};

        // `D` is an alias for `A` with only plain uses -- a property and array elements -- so `D`
        // itself is never eligible for inlining and its uses keep resolving to `A`'s definition.
        // `B` embeds `A` in its items' `allOf`; once the inlined `B` copy is visited, that
        // embedded reference must not unmark `A`, or `D`'s array elements start accepting
        // unknown fields.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": { "$ref": "#/definitions/A" },
                "a_wrap": { "allOf": [{ "$ref": "#/definitions/A" }] },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": { "$ref": "#/definitions/B" },
                "d_prop": { "$ref": "#/definitions/D" },
                "d_items": { "type": "array", "items": { "$ref": "#/definitions/D" } }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": {
                    "type": "array",
                    "items": { "type": "object", "allOf": [{ "$ref": "#/definitions/A" }] }
                },
                "D": { "$ref": "#/definitions/A" }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        // The alias's plain uses are inlined as isolated copies of `A`'s content, so the elements
        // reject unknown fields at their own sites regardless of `A`'s other uses.
        for site in ["d_prop", "d_items"] {
            let site_schema = actual_schema
                .schema
                .object
                .as_ref()
                .and_then(|object| object.properties.get(site))
                .unwrap_or_else(|| panic!("the {site} property should exist"))
                .as_object()
                .unwrap_or_else(|| panic!("the {site} property should be a schema object"));
            let inlined = match site_schema
                .array
                .as_ref()
                .and_then(|array| array.items.as_ref())
            {
                Some(SingleOrVec::Single(single)) => single.as_object(),
                _ => Some(site_schema),
            }
            .unwrap_or_else(|| panic!("the {site} site should carry inlined content"));
            assert!(
                inlined.reference.is_none(),
                "the {site} site should carry the aliased content, not a reference"
            );
            assert!(
                inlined
                    .object
                    .as_ref()
                    .and_then(|object| object.properties.get("key"))
                    .is_some(),
                "the {site} site should carry the aliased definition's properties"
            );
            let unevaluated_properties = inlined
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref());
            assert_eq!(
                unevaluated_properties,
                Some(&Schema::Bool(false)),
                "the {site} site should reject unknown fields"
            );
        }
    }

    #[test]
    fn inlining_keeps_caller_siblings_in_the_site_scope() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // The inlining site itself carries sibling references to `A`, while `B` has none of its
        // own. The siblings were eligible in the root scope, so visiting the merged schema in
        // `B`'s scope would leave the sibling `allOf` unmarking `A` and the sibling property
        // accepting unknown fields.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A" },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": {
                    "$ref": "#/definitions/B",
                    "allOf": [{ "$ref": "#/definitions/A" }],
                    "properties": { "a": { "$ref": "#/definitions/A" } }
                }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "type": "object", "properties": { "b": { "type": "string" } } }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(merged) = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .expect("the b_plain property should exist")
        else {
            panic!("the b_plain property should be a schema object");
        };
        let Schema::Object(sibling_a) = site_member(merged)
            .and_then(|site| site.object.as_ref())
            .and_then(|object| object.properties.get("a"))
            .expect("the sibling a property should exist")
        else {
            panic!("the sibling a property should be a schema object");
        };
        let unevaluated_properties = sibling_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn conflict_free_nested_references_stay_references() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `B` is inlined at the root, and its properties reference `M` and `N` with no conflicting
        // uses anywhere. Those references must not become eligible at the site scope: inlining them
        // duplicates the transitive reference graph on every nesting level, and merging a
        // referenced schema into a site that carries its own weaker constraints lets the site's
        // constraints win over the referenced schema's.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": { "$ref": "#/definitions/B" }
            },
            "definitions": {
                "M": { "type": "object", "properties": { "key": { "type": "string" } } },
                "N": {
                    "type": "integer",
                    "minimum": 10,
                    "metadata": { "description": "shared constraint" }
                },
                "B": {
                    "type": "object",
                    "properties": {
                        "m": { "$ref": "#/definitions/M" },
                        "n": { "$ref": "#/definitions/N", "minimum": 5 }
                    }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(inlined_b) = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .expect("the b_plain property should exist")
        else {
            panic!("the b_plain property should be a schema object");
        };
        let object = inlined_b
            .object
            .as_ref()
            .expect("the inlined copy should have object validation");
        for property in ["m", "n"] {
            let property_schema = object
                .properties
                .get(property)
                .unwrap_or_else(|| panic!("the {property} property should exist"))
                .as_object()
                .unwrap_or_else(|| panic!("the {property} property should be a schema object"));
            assert!(
                property_schema.reference.is_some(),
                "the {property} reference should not have been inlined"
            );
        }
    }

    #[test]
    fn composition_references_unmark_through_aliases() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `D` embeds the bare alias `C` in `allOf` and declares an `extra` field, while `E` keeps
        // `A` closed through a plain property reference. The unmark of `D`'s `allOf` member must
        // follow the alias to `A`: leaving `A` closed makes the composition fragment reject `D`'s
        // own declared fields.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "d_first": { "$ref": "#/definitions/D" },
                "d_items": { "type": "array", "items": { "$ref": "#/definitions/D" } },
                "e": { "$ref": "#/definitions/E" }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "C": { "$ref": "#/definitions/A" },
                "D": {
                    "type": "object",
                    "allOf": [{ "$ref": "#/definitions/C" }],
                    "properties": { "extra": { "type": "string" } }
                },
                "E": { "type": "object", "properties": { "a": { "$ref": "#/definitions/A" } } }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        // The composition use is isolated: `D`'s `allOf` member carries `A`'s content as its own
        // copy, while the shared `A` stays closed for `E`'s ordinary property.
        let Schema::Object(alias_target) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = alias_target
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));

        let Schema::Object(composer) = actual_schema
            .definitions
            .get("D")
            .expect("the D definition should exist")
        else {
            panic!("the D definition should be a schema object");
        };
        let composition_member = composer
            .subschemas
            .as_ref()
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.first())
            .and_then(Schema::as_object)
            .expect("the composition member should exist");
        assert!(
            composition_member.reference.is_none(),
            "the composition member should carry the aliased content, not a reference"
        );
        assert!(
            composition_member
                .object
                .as_ref()
                .and_then(|object| object.properties.get("key"))
                .is_some(),
            "the composition member should carry the aliased definition's properties"
        );
    }

    #[test]
    fn references_to_unmarkable_targets_are_not_inlined() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // `N` is a scalar constraint with an optional root use, and an array item references it
        // alongside its own weaker minimum. `N` cannot carry object closedness, so isolating it
        // buys nothing and merging it into the item would discard `N`'s stronger constraint.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "n_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/N" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/N", "minimum": 0 }
                }
            },
            "definitions": {
                "N": { "type": "integer", "minimum": 10 }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        assert!(
            item.reference.is_some(),
            "the array item should keep its reference to N"
        );
        assert_eq!(
            item.number.as_ref().and_then(|number| number.minimum),
            Some(0.0),
            "the item's own constraint should survive"
        );
    }

    #[test]
    fn nested_alias_references_propagate_their_canonical_target_eligibility() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `B` references the alias `C` through both `allOf` and a property, so the analysis
        // records those uses under `A`. The propagation must look the nested references up
        // under `A` as well, or the inlined `B` copy misses the isolation rules and its `allOf`
        // unmarks shared `A`.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": { "$ref": "#/definitions/B" },
                "c_plain": { "$ref": "#/definitions/C" }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "C": { "$ref": "#/definitions/A" },
                "B": {
                    "type": "object",
                    "allOf": [{ "$ref": "#/definitions/C" }],
                    "properties": { "c": { "$ref": "#/definitions/C" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let c_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("c_plain"))
            .expect("the c_plain property should exist")
            .as_object()
            .expect("the c_plain property should be a schema object");
        assert!(
            c_site.reference.is_none(),
            "the ordinary alias use should be an isolated copy, not a reference"
        );
        let unevaluated_properties = c_site
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn aliases_with_sibling_constraints_resolve_to_the_referenced_definition() {
        use vector_config_common::schema::{Schema, SingleOrVec, visit::Visitor as _};

        // The inlining site carries a declared `extra` property alongside its reference to the
        // alias `B`. Whether the referent is an alias is a property of the referenced
        // definition, not of the merged site: basing it on the site leaves the reference in
        // place, and a closed target then rejects the site's own declared field.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A" },
                "items": {
                    "type": "array",
                    "items": {
                        "$ref": "#/definitions/B",
                        "properties": { "extra": { "type": "string" } }
                    }
                }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "$ref": "#/definitions/A" }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        assert!(
            item.reference.is_none(),
            "the item should carry the aliased definition's content, not a reference"
        );
        let object = site_member(item)
            .and_then(|site| site.object.as_ref())
            .expect("the item should have object validation");
        assert!(
            object.properties.contains_key("extra"),
            "the site's own property should stay"
        );
        assert!(
            composition_member(item)
                .object
                .as_ref()
                .is_some_and(|object| object.properties.contains_key("key")),
            "the aliased definition's property should be composed alongside"
        );
        assert_eq!(
            item.object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false))
        );
    }

    #[test]
    fn scalar_constraints_of_inlined_mixed_targets_survive() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `A` accepts objects as well as integers and carries a stronger minimum. The plain-use
        // site has its own weaker sibling constraint, so flattening would drop `A`'s: the
        // reference stays and both constraints apply.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A", "minimum": 0 }
            },
            "definitions": {
                "A": {
                    "type": ["object", "integer"],
                    "minimum": 10,
                    "properties": { "key": { "type": "string" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .expect("the a_plain property should exist")
            .as_object()
            .expect("the a_plain property should be a schema object");
        assert!(a_site.reference.is_none(), "the site should be isolated");
        // The site keeps its own bound and the target's is composed alongside.
        assert_eq!(
            site_member(a_site)
                .and_then(|site| site.number.as_ref())
                .and_then(|number| number.minimum),
            Some(0.0),
            "the site's own constraint should stay"
        );
        assert_eq!(
            composition_member(a_site)
                .number
                .as_ref()
                .and_then(|number| number.minimum),
            Some(10.0),
            "the target's constraint should be composed alongside"
        );
        assert_eq!(
            a_site
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false))
        );
    }

    #[test]
    fn sites_with_scalar_constraints_are_still_isolated() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // Both the plain and the optional use carry their own weaker minimum. Skipping the
        // isolation because of the constraints would leave the optional branch unmarking the
        // shared definition, so the plain use must be inlined with the stricter bound.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": {
                    "oneOf": [
                        { "type": "null" },
                        { "$ref": "#/definitions/A", "minimum": 0 }
                    ]
                },
                "a_plain": { "$ref": "#/definitions/A", "minimum": 0 }
            },
            "definitions": {
                "A": {
                    "type": ["object", "integer"],
                    "minimum": 10,
                    "properties": { "key": { "type": "string" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .expect("the a_plain property should exist")
            .as_object()
            .expect("the a_plain property should be a schema object");
        assert!(a_site.reference.is_none());
        assert_eq!(
            site_member(a_site)
                .and_then(|site| site.number.as_ref())
                .and_then(|number| number.minimum),
            Some(0.0),
            "the site's own constraint should stay"
        );
        assert_eq!(
            composition_member(a_site)
                .number
                .as_ref()
                .and_then(|number| number.minimum),
            Some(10.0),
            "the target's constraint should be composed alongside"
        );
        assert_eq!(
            a_site
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false))
        );
    }

    #[test]
    fn array_constrained_targets_are_not_inlined() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // `N` is an array schema with a stronger `minItems`; it carries no object closedness,
        // so isolating it buys nothing and merging it into the item would drop the bound.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "n_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/N" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/N", "minItems": 0 }
                }
            },
            "definitions": {
                "N": {
                    "type": "array",
                    "minItems": 10,
                    "items": { "type": "integer" }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        assert!(
            item.reference.is_some(),
            "the array item should keep its reference to N"
        );
        assert_eq!(
            item.array.as_ref().and_then(|array| array.min_items),
            Some(0),
            "the item's own constraint should survive"
        );
    }

    #[test]
    fn mixed_object_scalar_targets_stay_eligible_for_isolation() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `A` accepts objects as well as scalars: string validation does not remove its object
        // closedness, so its plain and optional uses must still be isolated from each other.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A" }
            },
            "definitions": {
                "A": {
                    "type": ["object", "string"],
                    "minLength": 1,
                    "properties": { "key": { "type": "string" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .expect("the a_plain property should exist")
            .as_object()
            .expect("the a_plain property should be a schema object");
        assert!(
            a_site.reference.is_none(),
            "the plain use should be an isolated copy, not a reference"
        );
        let unevaluated_properties = a_site
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(unevaluated_properties, Some(&Schema::Bool(false)));
    }

    #[test]
    fn alias_annotations_with_differently_shaped_values_do_not_panic() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // The alias's `_metadata` carries a differently shaped value than the target's; a
        // discriminant-asserting merge would abort schema generation.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": { "$ref": "#/definitions/B" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "_metadata": { "docs": { "examples": ["first", "second"] } }
                },
                "B": {
                    "$ref": "#/definitions/A",
                    "_metadata": { "docs": { "examples": "only" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .and_then(Schema::as_object)
            .expect("the b_plain property should be a schema object");
        assert_eq!(
            b_site.extensions.get("_metadata"),
            Some(&serde_json::json!({ "docs": { "examples": "only" } })),
            "the alias's extension should override the target's"
        );
    }

    #[test]
    fn single_form_items_are_conjoined_not_concatenated() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // `N`'s elements must be integers of at least 10; the site's own item schema carries a
        // weaker bound. Merging the two single-form item schemas must not concatenate them
        // into positional validation.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "n_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/N" }] },
                "items": {
                    "type": "array",
                    "items": {
                        "$ref": "#/definitions/N",
                        "items": { "minimum": 0 }
                    }
                }
            },
            "definitions": {
                "N": {
                    "type": "array",
                    "items": { "type": "integer", "minimum": 10 }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the inlined item schema should exist");
        let inner = site_member(item)
            .and_then(|site| site.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the site's item schema should stay single-form");
        assert_eq!(
            inner.number.as_ref().and_then(|number| number.minimum),
            Some(0.0),
            "the site's own bound should stay"
        );
        let member_inner = composition_member(item)
            .array
            .as_ref()
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the composed member's item schema should stay single-form");
        assert_eq!(
            member_inner
                .number
                .as_ref()
                .and_then(|number| number.minimum),
            Some(10.0),
            "every element should also satisfy the referenced schema's bound"
        );
    }

    #[test]
    fn object_bounds_are_conjoined_at_inlined_sites() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // `A` requires at least two properties; the site's own bound is weaker.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/A", "minProperties": 0 }
                }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "minProperties": 2,
                    "properties": {
                        "one": { "type": "string" },
                        "two": { "type": "string" }
                    }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the inlined item schema should exist");
        assert_eq!(
            site_member(item)
                .and_then(|site| site.object.as_ref())
                .and_then(|object| object.min_properties),
            Some(0),
            "the site's own bound should stay"
        );
        assert_eq!(
            composition_member(item)
                .object
                .as_ref()
                .and_then(|object| object.min_properties),
            Some(2),
            "the referenced schema's bound should be composed alongside"
        );
    }

    #[test]
    fn non_bound_assertions_survive_as_composition_members() {
        use vector_config_common::schema::visit::Visitor as _;

        // `multipleOf` cannot be expressed as a stricter bound; the referenced schema's
        // assertion must be validated alongside the merged copy.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A", "multipleOf": 2 }
            },
            "definitions": {
                "A": {
                    "type": ["object", "integer"],
                    "multipleOf": 3,
                    "properties": { "key": { "type": "string" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .expect("the a_plain property should exist")
            .as_object()
            .expect("the a_plain property should be a schema object");
        let site_member =
            site_member(a_site).expect("the site's own assertion should join the conjunction");
        assert_eq!(
            site_member
                .number
                .as_ref()
                .and_then(|number| number.multiple_of),
            Some(2.0),
            "the site's own assertion should stay in place"
        );
        let composition_member = composition_member(a_site);
        assert_eq!(
            composition_member
                .number
                .as_ref()
                .and_then(|number| number.multiple_of),
            Some(3.0)
        );
    }

    #[test]
    fn composed_item_references_both_survive() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // The site's item schema references `B` and the target's references `A`: a merge
        // retains only one of the two references, so both are composed instead.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "n_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/N" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/N", "items": { "$ref": "#/definitions/B" } }
                }
            },
            "definitions": {
                "A": { "type": "integer", "minimum": 10 },
                "B": { "type": "integer", "minimum": 0 },
                "N": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/A" }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        let site_inner = site_member(item)
            .and_then(|site| site.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the site's item schema should stay");
        assert_eq!(
            site_inner.reference.as_deref(),
            Some("#/definitions/B"),
            "the site's item reference should stay"
        );
        let member_item = composition_member(item)
            .array
            .as_ref()
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the member's item schema should exist");
        assert_eq!(
            member_item.reference.as_deref(),
            Some("#/definitions/A"),
            "the target's item reference should stay"
        );
    }

    #[test]
    fn overlapping_property_constraints_stay_conjoined() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // The site overrides one of `A`'s properties with a weaker bound: both bounds apply
        // through composition instead of the merge keeping only the site's.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "items": {
                    "type": "array",
                    "items": {
                        "$ref": "#/definitions/A",
                        "properties": { "key": { "minimum": 0 } }
                    }
                }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "integer", "minimum": 10 } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        let site_key = site_member(item)
            .and_then(|site| site.object.as_ref())
            .and_then(|object| object.properties.get("key"))
            .and_then(|key| key.as_object())
            .expect("the site's property should stay");
        assert_eq!(
            site_key.number.as_ref().and_then(|number| number.minimum),
            Some(0.0)
        );
        let member_key = composition_member(item)
            .object
            .as_ref()
            .and_then(|object| object.properties.get("key"))
            .and_then(|key| key.as_object())
            .expect("the member's property should exist");
        assert_eq!(
            member_key.number.as_ref().and_then(|number| number.minimum),
            Some(10.0)
        );
    }

    #[test]
    fn use_site_extension_collisions_do_not_panic() {
        use vector_config_common::schema::visit::Visitor as _;

        // The use site's `_metadata` carries a differently shaped value than the target's;
        // generation must not abort, and the site's value takes precedence.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": {
                    "$ref": "#/definitions/A",
                    "_metadata": { "docs": { "examples": "single" } }
                }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "_metadata": { "docs": { "examples": ["first", "second"] } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        assert_eq!(
            a_site.extensions.get("_metadata"),
            Some(&serde_json::json!({ "docs": { "examples": "single" } })),
            "the site's value should take precedence"
        );
    }

    #[test]
    fn composed_sites_inherit_the_referent_annotations() {
        use vector_config_common::schema::visit::Visitor as _;

        // A content-bearing site has annotations of its own, so the referent's description
        // and `_metadata` must still fill the site's gaps -- the referent is the lowest
        // annotation layer.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": {
                    "$ref": "#/definitions/A",
                    "minimum": 0,
                    "description": "site description"
                }
            },
            "definitions": {
                "A": {
                    "type": ["object", "integer"],
                    "minimum": 10,
                    "description": "referent description",
                    "properties": { "key": { "type": "string" } },
                    "_metadata": { "docs": { "advanced": true } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        assert_eq!(
            a_site
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.description.as_deref()),
            Some("site description"),
            "the site's own description should win"
        );
        assert!(
            a_site.extensions.contains_key("_metadata"),
            "the referent's extension should fill the site's gap"
        );
    }

    #[test]
    fn composed_sites_keep_every_referent_validation_form() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // One referent exercising every form the merge used to weaken: a tuple-form items
        // list, an enum, a pattern, a required key, and a maxProperties bound. The composed
        // member must carry them all intact.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A", "minimum": 0 }
            },
            "definitions": {
                "A": {
                    "type": ["object", "integer"],
                    "minimum": 10,
                    "enum": [1, 2, 3],
                    "maxProperties": 5,
                    "properties": { "key": { "type": "string", "pattern": "^a" } },
                    "required": ["key"],
                    "items": [
                        { "type": "integer", "minimum": 10 },
                        { "type": "string" }
                    ]
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let member = composition_member(
            actual_schema
                .schema
                .object
                .as_ref()
                .and_then(|object| object.properties.get("a_plain"))
                .and_then(|site| site.as_object())
                .expect("the a_plain property should be a schema object"),
        );
        assert_eq!(
            member.enum_values,
            Some(vec![
                serde_json::json!(1),
                serde_json::json!(2),
                serde_json::json!(3)
            ])
        );
        let object = member
            .object
            .as_ref()
            .expect("the member's object validation");
        assert_eq!(object.max_properties, Some(5));
        assert!(object.required.contains("key"));
        assert!(object.properties.contains_key("key"));
        let key = object
            .properties
            .get("key")
            .and_then(|key| key.as_object())
            .expect("the member's property should exist");
        assert_eq!(
            key.string
                .as_ref()
                .and_then(|string| string.pattern.as_deref()),
            Some("^a")
        );
        let items = member
            .array
            .as_ref()
            .and_then(|array| array.items.as_ref())
            .expect("the member's items should exist");
        assert!(
            matches!(items, SingleOrVec::Vec(multiple) if multiple.len() == 2),
            "the tuple form should survive intact"
        );
    }

    #[test]
    fn overlay_annotations_replace_same_shape_arrays() {
        use super::overlay_annotations;
        use serde_json::Value;
        use vector_config_common::schema::Map;
        // Array-valued collisions replace rather than concatenate: the higher-precedence
        // layer's list is the whole value.
        let mut destination: Map<String, Value> = Map::new();
        destination.insert(
            "_metadata".to_string(),
            serde_json::json!({ "docs": { "examples": ["first", "second"] } }),
        );
        let mut source: Map<String, Value> = Map::new();
        source.insert(
            "_metadata".to_string(),
            serde_json::json!({ "docs": { "examples": ["only"] } }),
        );

        overlay_annotations(&mut destination, &source);

        assert_eq!(
            destination.get("_metadata"),
            Some(&serde_json::json!({ "docs": { "examples": ["only"] } })),
            "the source's list should replace the destination's"
        );
    }

    #[test]
    fn enum_only_conjunctions_are_not_closed() {
        use vector_config_common::schema::{Schema, SingleOrVec, visit::Visitor as _};

        // An enum-only referent composed beside a bound-carrying site: neither evaluates
        // property names, so the composition must not close the site.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "n_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/N" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/N", "minProperties": 0 }
                }
            },
            "definitions": {
                "N": { "enum": [{ "key": "ok" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        let closed = item
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref())
            == Some(&Schema::Bool(false));
        assert!(!closed, "an enum-only conjunction must not be closed");
        assert!(
            composition_member(item).enum_values.is_some(),
            "the enum must survive in the composed member"
        );
    }

    #[test]
    fn alias_metadata_precedes_the_referent_metadata() {
        use vector_config_common::schema::visit::Visitor as _;

        // The alias and the target both carry a title: the alias's must win, so the referent
        // carrier has to be applied after the alias's.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": { "$ref": "#/definitions/B" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "title": "target title",
                    "properties": { "key": { "type": "string" } }
                },
                "B": { "$ref": "#/definitions/A", "title": "alias title" }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .and_then(|site| site.as_object())
            .expect("the b_plain property should be a schema object");
        assert_eq!(
            b_site
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.title.as_deref()),
            Some("alias title"),
            "the alias's title should win over the target's"
        );
    }

    #[test]
    fn composed_members_keep_the_referent_metadata() {
        use vector_config_common::schema::visit::Visitor as _;

        // The docs resolver reads each composition member independently, so the member must
        // keep the referent's metadata (e.g. enum tagging) rather than only the site.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A", "minimum": 0 }
            },
            "definitions": {
                "A": {
                    "type": ["object", "integer"],
                    "minimum": 10,
                    "properties": { "key": { "type": "string" } },
                    "_metadata": { "docs": { "enum_tagging": "inline" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let member = composition_member(
            actual_schema
                .schema
                .object
                .as_ref()
                .and_then(|object| object.properties.get("a_plain"))
                .and_then(|site| site.as_object())
                .expect("the a_plain property should be a schema object"),
        );
        assert!(
            member.extensions.contains_key("_metadata"),
            "the member should keep the referent's metadata"
        );
    }

    #[test]
    fn referents_with_siblings_do_not_expose_their_target() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `B` references `A` while carrying its own enum: inlining `B` must not leave a live
        // reference through which the unmark opens shared `A` for the plain use.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": { "$ref": "#/definitions/A" },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_items": { "type": "array", "items": { "$ref": "#/definitions/B" } }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "$ref": "#/definitions/A", "enum": [{ "key": "k" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = shared_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "shared A must stay closed for the plain use"
        );
    }

    #[test]
    fn composed_content_carries_alias_chain_annotations() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // `B` references `A` beside a validation sibling, and the reference hops through the
        // alias `C`, which carries a `_metadata` annotation: inlining `B` must keep `C`'s
        // annotation, matching what reference expansion previously preserved.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_items": { "type": "array", "items": { "$ref": "#/definitions/B" } },
                "c_plain": { "$ref": "#/definitions/C" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "minProperties": 1,
                    "properties": { "key": { "type": "string" } }
                },
                "C": {
                    "$ref": "#/definitions/A",
                    "_metadata": { "docs": { "hidden": true } }
                },
                "B": { "$ref": "#/definitions/C", "minProperties": 0 }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        assert!(
            b_item
                .extensions
                .get("_metadata")
                .is_some_and(
                    |metadata| metadata.pointer("/docs/hidden") == Some(&serde_json::json!(true))
                ),
            "the intermediate alias's annotation must survive the composition"
        );
    }

    #[test]
    fn composed_content_keeps_its_own_extension_keys_over_aliases() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // `B` references the alias `C` beside a validation sibling, and both carry a
        // conflicting `_metadata` value: the composed content must keep its own.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_items": { "type": "array", "items": { "$ref": "#/definitions/B" } },
                "c_plain": { "$ref": "#/definitions/C" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "minProperties": 1,
                    "properties": { "key": { "type": "string" } }
                },
                "C": {
                    "$ref": "#/definitions/A",
                    "_metadata": { "docs": { "hidden": true } }
                },
                "B": {
                    "$ref": "#/definitions/C",
                    "minProperties": 0,
                    "_metadata": { "docs": { "hidden": false } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        assert_eq!(
            b_item
                .extensions
                .get("_metadata")
                .and_then(|metadata| metadata.pointer("/docs/hidden")),
            Some(&serde_json::json!(false)),
            "the composed definition's own value must win over the alias's"
        );
    }

    #[test]
    fn reference_composition_members_evaluate_names_through_their_target() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `B`'s `allOf` member is a reference to the object `A`: the conjunction evaluates
        // names through the reference, so the closure must survive.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "b_plain": { "$ref": "#/definitions/B", "minimum": 0 }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "allOf": [{ "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .and_then(|site| site.as_object())
            .expect("the b_plain property should be a schema object");
        assert_eq!(
            b_site
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false)),
            "a conjunction evaluating names through a reference must stay closed"
        );
    }

    #[test]
    fn members_with_validation_and_a_reference_unmark_both() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `D`'s `allOf` member declares `extra` beside a reference to the closed `A`: the
        // reference's closedness must not reject the member's own declared field.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_items": { "type": "array", "items": { "$ref": "#/definitions/A", "minimum": 0 } },
                "d_first": { "$ref": "#/definitions/D" },
                "d_second": { "$ref": "#/definitions/D" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } }
                },
                "D": {
                    "type": "object",
                    "allOf": [{
                        "$ref": "#/definitions/A",
                        "properties": { "extra": { "type": "string" } }
                    }]
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        assert_eq!(
            shared_a
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(true)),
            "the fragment's reference target must be unmarked for the fragment's own fields"
        );
    }

    #[test]
    fn extension_carried_validation_keywords_stay_scoped() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // `contains` is typed but its bound `minContains` rides in extensions: the site's
        // weaker bound must not replace the referent's.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "n_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/N" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/N", "minContains": 0 }
                }
            },
            "definitions": {
                "N": {
                    "type": "array",
                    "contains": { "type": "integer" },
                    "minContains": 2
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        // The site composes (extension-bounded), so its own bound stays inert beside no
        // site-level `contains` and the referent's stricter bound governs the member.
        assert_eq!(
            composition_member(item).extensions.get("minContains"),
            Some(&serde_json::json!(2)),
            "the referent's bound must govern its own contains on the member"
        );
    }

    #[test]
    fn synthetic_composition_members_do_not_evaluate_properties() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // An explicit unevaluatedProperties: true on the composition member evaluates every
        // property for the outer schema in draft 2019-09, so the outer closure would stop
        // rejecting unknown keys.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_plain": { "$ref": "#/definitions/A", "minProperties": 0 }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        let member = composition_member(a_site);
        let member_marking = member
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_ne!(
            member_marking,
            Some(&Schema::Bool(true)),
            "the composition member must not explicitly evaluate properties"
        );
        assert_eq!(
            a_site
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false)),
            "the outer closure must stay authoritative"
        );
    }

    #[test]
    fn composed_members_keep_their_contains_bounds() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // The referent's `minContains` governs its own `contains`: hoisting it onto the
        // caller would constrain the caller's different `contains`.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "n_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/N" }] },
                "items": {
                    "type": "array",
                    "items": {
                        "$ref": "#/definitions/N",
                        "contains": { "type": "string" }
                    }
                }
            },
            "definitions": {
                "N": {
                    "type": "array",
                    "contains": { "type": "integer" },
                    "minContains": 2
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        assert!(
            !item.extensions.contains_key("minContains"),
            "the referent's contains-bound must stay on the member, not the caller"
        );
        assert!(
            composition_member(item)
                .extensions
                .contains_key("minContains"),
            "the member must keep its own contains-bound"
        );
    }

    #[test]
    fn unmark_follows_references_of_validating_dependencies() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `D`'s `allOf` references `B`, which carries its own `extra` property beside a
        // reference to `A`: unmarking the member must follow through to `A`, or `A`'s
        // closure rejects the fragment's declared field.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "a_items": { "type": "array", "items": { "$ref": "#/definitions/A", "minProperties": 0 } },
                "d_first": { "$ref": "#/definitions/D" },
                "d_second": { "$ref": "#/definitions/D" }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": {
                    "$ref": "#/definitions/A",
                    "type": "object",
                    "properties": { "extra": { "type": "string" } }
                },
                "D": {
                    "type": "object",
                    "allOf": [{ "$ref": "#/definitions/B" }]
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        assert_eq!(
            shared_a
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(true)),
            "the retained dependency's target must be unmarked for the fragment's fields"
        );
    }

    #[test]
    fn extension_bounded_sites_compose_instead_of_merging() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // The site's `maxContains` rides in extensions beside a reference to the
        // `contains`-bearing `N`: merging would attach the bound to the copied `contains`
        // with contradictory semantics, so the site composes instead.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "n_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/N" }] },
                "items": {
                    "type": "array",
                    "items": { "$ref": "#/definitions/N", "maxContains": 0 }
                }
            },
            "definitions": {
                "N": {
                    "type": "array",
                    "contains": { "type": "integer" }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("items"))
            .and_then(|items| items.as_object())
            .and_then(|items| items.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the items schema should exist");
        assert!(
            item.subschemas
                .as_ref()
                .and_then(|subschemas| subschemas.all_of.as_ref())
                .is_some(),
            "the extension-bounded site should compose, not merge"
        );
    }

    #[test]
    fn composed_alias_targets_keep_their_scope_for_eligibility() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `D` inlines through the alias `B` into `C`'s content. `C` uses `A` as both a
        // property and an `allOf` member, so `A`'s eligibility is keyed to `C`'s scope:
        // the composition must carry `C`'s scope along, or the copied `allOf` unmarks the
        // shared `A` for the plain use in `E`.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "d_plain": { "$ref": "#/definitions/D" },
                "d_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/D" }] },
                "e_prop": { "$ref": "#/definitions/E" }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "C": {
                    "type": "object",
                    "properties": { "a_prop": { "$ref": "#/definitions/A" } },
                    "allOf": [{ "$ref": "#/definitions/A" }]
                },
                "B": { "$ref": "#/definitions/C" },
                "D": { "$ref": "#/definitions/B", "minProperties": 0 },
                "E": {
                    "type": "object",
                    "properties": { "a_plain": { "$ref": "#/definitions/A" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = shared_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "the shared A must stay closed: the composed alias target's scope is part of the composition"
        );
    }

    #[test]
    fn element_item_validation_siblings_are_uses() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // The array item references `B` and its property `p` references `A`. Skipping `p`
        // leaves `A` with the `allOf` referrer alone, so the unmark opens it globally and
        // `p` accepts unknown keys; recording the sibling keeps the `allOf` use flattened.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "arr": { "$ref": "#/definitions/P" }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "type": "object", "properties": { "b": { "type": "string" } } },
                "P": {
                    "type": "object",
                    "properties": {
                        "arr": {
                            "type": "array",
                            "items": {
                                "$ref": "#/definitions/B",
                                "properties": { "p": { "$ref": "#/definitions/A" } }
                            }
                        }
                    }
                },
                "Q": {
                    "allOf": [
                        { "$ref": "#/definitions/A", "properties": { "q_extra": { "type": "string" } } }
                    ]
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = shared_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "the item's property use must join the balancing so the allOf use flattens instead of unmarking A"
        );
    }

    #[test]
    fn schema_valued_unevaluated_properties_survive_inlining() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `A` constrains extra keys to strings and is inlined into the plain use (the
        // smaller referrer group). Clearing `unevaluatedProperties` wholesale would swap
        // that assertion for `false` and reject extra string-valued keys the original
        // definition allows.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": { "$ref": "#/definitions/A" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "unevaluatedProperties": { "type": "string" }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let inlined = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|a_plain| a_plain.as_object())
            .expect("the inlined a_plain should exist");
        let unevaluated_properties = inlined
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Object(
                serde_json::from_value::<vector_config_common::schema::SchemaObject>(json!({
                    "type": "string"
                }))
                .expect("the assertion schema should deserialize")
            )),
            "the schema-valued unevaluatedProperties assertion must survive the inlining copy"
        );
    }

    #[test]
    fn dependent_required_assertions_stay_on_their_schemas() {
        use vector_config_common::schema::visit::Visitor as _;

        // The item requires `id` when `kind` is present; `A` requires `name` for the same
        // trigger. Treating the item as bare merges the referent in and the site's overlay
        // replaces `A`'s list, so an item with `kind` and `id` but no `name` is accepted.
        // Composing keeps each list on the schema that declared it.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "arr": { "$ref": "#/definitions/P" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string" },
                        "name": { "type": "string" },
                        "id": { "type": "string" }
                    },
                    "required": ["name"],
                    "dependentRequired": { "kind": ["name"] }
                },
                "P": {
                    "type": "object",
                    "properties": {
                        "arr": {
                            "type": "array",
                            "items": {
                                "$ref": "#/definitions/A",
                                "dependentRequired": { "kind": ["id"] }
                            }
                        }
                    }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .definitions
            .get("P")
            .and_then(|p| p.as_object())
            .and_then(|p| p.object.as_ref())
            .and_then(|object| object.properties.get("arr"))
            .and_then(|arr| arr.as_object())
            .and_then(|arr| arr.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                vector_config_common::schema::SingleOrVec::Single(single) => single.as_object(),
                vector_config_common::schema::SingleOrVec::Vec(_) => None,
            })
            .expect("the item schema should exist");
        assert_eq!(
            site_member(item).and_then(|site| site.extensions.get("dependentRequired")),
            Some(&json!({ "kind": ["id"] })),
            "the item keeps its own dependentRequired assertion"
        );
        let member = composition_member(item);
        assert_eq!(
            member.extensions.get("dependentRequired"),
            Some(&json!({ "kind": ["name"] })),
            "the composed referent keeps its dependentRequired assertion alongside"
        );
    }

    #[test]
    fn synthetic_conjunctions_do_not_close_open_schemas() {
        use vector_config_common::schema::SingleOrVec;
        use vector_config_common::schema::visit::Visitor as _;

        // Neither the item -- `minProperties` beside a reference -- nor the referent, which
        // declares properties without `type: object`, closes the object on its own. The
        // synthetic `allOf` introduced by inlining must not become the reason for closure.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "arr": { "$ref": "#/definitions/P" }
            },
            "definitions": {
                "A": { "properties": { "key": { "type": "string" } } },
                "P": {
                    "type": "object",
                    "properties": {
                        "arr": {
                            "type": "array",
                            "items": { "$ref": "#/definitions/A", "minProperties": 1 }
                        }
                    }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .definitions
            .get("P")
            .and_then(|p| p.as_object())
            .and_then(|p| p.object.as_ref())
            .and_then(|object| object.properties.get("arr"))
            .and_then(|arr| arr.as_object())
            .and_then(|arr| arr.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the item schema should exist");
        assert!(
            item.subschemas
                .as_ref()
                .and_then(|subschemas| subschemas.all_of.as_ref())
                .is_some(),
            "the minProperties-bounded item should compose, not merge"
        );
        let unevaluated_properties = item
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties, None,
            "a site whose sides were both open must stay open after the synthetic conjunction"
        );
    }

    #[test]
    fn scalar_bound_targets_carrying_references_stay_eligible() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `B` is not markable itself and carries scalar bounds, but its reference resolves
        // to the markable `A`, so it still carries object closedness. Excluding it from
        // isolation leaves the optional use a live reference whose chain unmarking opens
        // `A`, and the plain `B` starts accepting unknown keys.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_plain": { "$ref": "#/definitions/B" },
                "d1": { "$ref": "#/definitions/D1" }
            },
            "definitions": {
                "A": {
                    "type": ["object", "string"],
                    "properties": { "key": { "type": "string" } }
                },
                "B": {
                    "$ref": "#/definitions/A",
                    "minLength": 1,
                    "minProperties": 1
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = shared_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "a scalar-bound target whose reference carries closedness must stay eligible for isolation"
        );
    }

    #[test]
    fn property_validation_siblings_are_uses() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // The property `p` references `B` and its nested field `q` references `A`. Skipping
        // `q` leaves `A` with the `allOf` referrer alone, so the unmark opens it globally
        // and `q` accepts unknown keys; recording the sibling keeps the `allOf` use
        // flattened.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "p_holder": { "$ref": "#/definitions/P" }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "type": "object", "properties": { "b": { "type": "string" } } },
                "P": {
                    "type": "object",
                    "properties": {
                        "p": {
                            "$ref": "#/definitions/B",
                            "properties": { "q": { "$ref": "#/definitions/A" } }
                        }
                    }
                },
                "Q": {
                    "allOf": [
                        { "$ref": "#/definitions/A", "properties": { "q_extra": { "type": "string" } } }
                    ]
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = shared_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "the property's sibling use must join the balancing so the allOf use flattens instead of unmarking A"
        );
    }

    #[test]
    fn copied_sibling_references_gain_the_site_scope() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `D` inlines through the alias `B` into `C`'s content, where the property
        // `x_prop` references `F` beside an `allOf` use of `A`. The propagation must see
        // that sibling use, or the copied `allOf` unmarks the shared `A` for `E`'s plain
        // use.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "d_plain": { "$ref": "#/definitions/D" },
                "d_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/D" }] },
                "e_prop": { "$ref": "#/definitions/E" }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "F": { "type": "object", "properties": { "f": { "type": "string" } } },
                "C": {
                    "type": "object",
                    "properties": {
                        "a_plain": { "$ref": "#/definitions/A" },
                        "x_prop": { "$ref": "#/definitions/F", "allOf": [{ "$ref": "#/definitions/A" }] }
                    }
                },
                "B": { "$ref": "#/definitions/C" },
                "D": { "$ref": "#/definitions/B", "minProperties": 0 },
                "E": {
                    "type": "object",
                    "properties": { "a_use": { "$ref": "#/definitions/A" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = shared_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "the sibling's reference inside the composed copy must gain the inlining site's scope"
        );
    }

    #[test]
    fn composed_chains_do_not_close_open_referents() {
        use vector_config_common::schema::{SingleOrVec, visit::Visitor as _};

        // Neither the item -- `minProperties` beside a reference -- nor the referent chain
        // (`B` carries its own bound and a reference to the open `A`) closes on its own.
        // The synthetic `allOf` the composition adds must not become the reason for
        // closure.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "arr": { "$ref": "#/definitions/P" }
            },
            "definitions": {
                "A": { "properties": { "key": { "type": "string" } } },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 },
                "P": {
                    "type": "object",
                    "properties": {
                        "arr": {
                            "type": "array",
                            "items": { "$ref": "#/definitions/B", "minProperties": 1 }
                        }
                    }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .definitions
            .get("P")
            .and_then(|p| p.as_object())
            .and_then(|p| p.object.as_ref())
            .and_then(|object| object.properties.get("arr"))
            .and_then(|arr| arr.as_object())
            .and_then(|arr| arr.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the item schema should exist");
        let unevaluated_properties = item
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties, None,
            "an open referent chain must not become closed by the synthetic conjunction alone"
        );
    }

    #[test]
    fn authored_item_closure_survives_inlining() {
        use vector_config_common::schema::{Schema, SingleOrVec, visit::Visitor as _};

        // The item explicitly sets `unevaluatedProperties: false` beside its reference to
        // the open `A`: the openness corrections only undo marking the visitor itself
        // applied, never the authored closure.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "arr": { "$ref": "#/definitions/P" }
            },
            "definitions": {
                "A": { "properties": { "key": { "type": "string" } } },
                "P": {
                    "type": "object",
                    "properties": {
                        "arr": {
                            "type": "array",
                            "items": {
                                "$ref": "#/definitions/A",
                                "minProperties": 1,
                                "unevaluatedProperties": false
                            }
                        }
                    }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .definitions
            .get("P")
            .and_then(|p| p.as_object())
            .and_then(|p| p.object.as_ref())
            .and_then(|object| object.properties.get("arr"))
            .and_then(|arr| arr.as_object())
            .and_then(|arr| arr.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the item schema should exist");
        let unevaluated_properties = item
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "an explicitly closed item must stay closed after inlining"
        );
    }

    #[test]
    fn composed_members_keep_authored_unevaluated_properties() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `A` allows extra string-valued keys and the plain use carries a sibling bound,
        // so it composes: the referent's member must keep the authored assertion -- the
        // unmark neutralizes boolean marking, not the author's constraint.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": { "$ref": "#/definitions/A", "minProperties": 0 }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "unevaluatedProperties": { "type": "string" }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        let member = composition_member(a_site);
        let unevaluated_properties = member
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Object(
                serde_json::from_value::<vector_config_common::schema::SchemaObject>(json!({
                    "type": "string"
                }))
                .expect("the assertion schema should deserialize")
            )),
            "the composed member must keep the referent's authored unevaluatedProperties assertion"
        );
    }

    #[test]
    fn dependent_schemas_assertions_stay_on_their_schemas() {
        use vector_config_common::schema::visit::Visitor as _;

        // The item's dependency requires `id` to be a string when `kind` is present; the
        // referent's requires it to be an integer. Overlaying the referent's dependency
        // onto the item merges the two and can weaken the item's own; composing keeps
        // each list on the schema that declared it.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "arr": { "$ref": "#/definitions/P" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string" },
                        "id": { "type": "string" }
                    },
                    "dependentSchemas": {
                        "kind": { "properties": { "id": { "type": "integer" } } }
                    }
                },
                "P": {
                    "type": "object",
                    "properties": {
                        "arr": {
                            "type": "array",
                            "items": {
                                "$ref": "#/definitions/A",
                                "dependentSchemas": {
                                    "kind": { "properties": { "id": { "type": "string" } } }
                                }
                            }
                        }
                    }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .definitions
            .get("P")
            .and_then(|p| p.as_object())
            .and_then(|p| p.object.as_ref())
            .and_then(|object| object.properties.get("arr"))
            .and_then(|arr| arr.as_object())
            .and_then(|arr| arr.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                vector_config_common::schema::SingleOrVec::Single(single) => single.as_object(),
                vector_config_common::schema::SingleOrVec::Vec(_) => None,
            })
            .expect("the item schema should exist");
        assert_eq!(
            site_member(item).and_then(|site| site.extensions.get("dependentSchemas")),
            Some(&json!({ "kind": { "properties": { "id": { "type": "string" } } } })),
            "the item keeps its own dependentSchemas assertion"
        );
        assert_eq!(
            composition_member(item).extensions.get("dependentSchemas"),
            Some(&json!({ "kind": { "properties": { "id": { "type": "integer" } } } })),
            "the composed referent keeps its dependentSchemas assertion alongside"
        );
        assert_eq!(
            item.extensions.get("dependentSchemas"),
            None,
            "the site carries no overlaid copy of the referent's dependency"
        );
    }

    #[test]
    fn unevaluated_items_stay_beside_the_conjunction() {
        use vector_config_common::schema::{Schema, SingleOrVec, visit::Visitor as _};

        // The item references the integer-array `A` beside `unevaluatedItems: false`:
        // inside a composition member that bound can no longer see the items the
        // referent evaluates, so it stays beside the `allOf` on the item itself.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "arr": { "$ref": "#/definitions/P" }
            },
            "definitions": {
                "A": { "type": "array", "items": { "type": "integer" } },
                "P": {
                    "type": "object",
                    "properties": {
                        "arr": {
                            "type": "array",
                            "items": { "$ref": "#/definitions/A", "unevaluatedItems": false }
                        }
                    }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let item = actual_schema
            .definitions
            .get("P")
            .and_then(|p| p.as_object())
            .and_then(|p| p.object.as_ref())
            .and_then(|object| object.properties.get("arr"))
            .and_then(|arr| arr.as_object())
            .and_then(|arr| arr.array.as_ref())
            .and_then(|array| array.items.as_ref())
            .and_then(|items| match items {
                SingleOrVec::Single(single) => single.as_object(),
                SingleOrVec::Vec(_) => None,
            })
            .expect("the item schema should exist");
        assert_eq!(
            item.array
                .as_ref()
                .and_then(|array| array.unevaluated_items.as_deref()),
            Some(&Schema::Bool(false)),
            "the item keeps unevaluatedItems beside the conjunction"
        );
        assert!(
            site_member(item)
                .and_then(|site| site.array.as_ref())
                .and_then(|array| array.unevaluated_items.as_ref())
                .is_none(),
            "the composition member does not carry the bound away from the evaluated items"
        );
    }

    #[test]
    fn site_unevaluated_properties_stay_beside_the_conjunction() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // The site's authored `unevaluatedProperties: {type: string}` must stay beside the
        // generated `allOf`: inside a member it can no longer see the properties the
        // referent's member evaluates, so `key` would be treated as an extra property and
        // rejected for not being a string.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": {
                    "$ref": "#/definitions/A",
                    "minProperties": 0,
                    "unevaluatedProperties": { "type": "string" }
                }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "integer" } }
                },
                "D1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] },
                "D2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        let unevaluated_properties = a_site
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Object(
                serde_json::from_value::<vector_config_common::schema::SchemaObject>(json!({
                    "type": "string"
                }))
                .expect("the assertion schema should deserialize")
            )),
            "the site's authored unevaluatedProperties stays beside the conjunction"
        );
    }

    #[test]
    fn chain_unmarks_preserve_authored_unevaluated_properties() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `A` allows extra string-valued keys and is reached through `B`'s reference.
        // The unmark's chain traversal must not overwrite that authored assertion with
        // boolean marking, or `{key: 1, extra: 42}` stops being rejected.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "p1": { "$ref": "#/definitions/P1" },
                "p2": { "$ref": "#/definitions/P2" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "integer" } },
                    "unevaluatedProperties": { "type": "string" }
                },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 },
                "P1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "P2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = shared_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Object(
                serde_json::from_value::<vector_config_common::schema::SchemaObject>(json!({
                    "type": "string"
                }))
                .expect("the assertion schema should deserialize")
            )),
            "the chain unmark must preserve A's authored unevaluatedProperties assertion"
        );
    }

    #[test]
    fn synthesized_chain_markings_are_cleared_recursively() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // Two constrained reference hops: `C` references `B`, `B` references `A`, each with
        // a sibling bound. The merged copy carries a nested conjunction chain, and every
        // synthesized member's boolean marking must be cleared -- an innermost
        // `unevaluatedProperties: true` evaluates every property for the outer schema and
        // defeats its closure.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "c_plain": { "$ref": "#/definitions/C" },
                "c_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/C" }] }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 },
                "C": { "$ref": "#/definitions/B", "minProperties": 0 }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let c_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("c_plain"))
            .and_then(|site| site.as_object())
            .expect("the c_plain property should be a schema object");
        let innermost = c_site
            .subschemas
            .as_ref()
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.first())
            .and_then(Schema::as_object)
            .and_then(|b_composed| b_composed.subschemas.as_ref())
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.first())
            .and_then(Schema::as_object)
            .expect("the synthesized chain should exist");
        let unevaluated_properties = innermost
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_ne!(
            unevaluated_properties,
            Some(&Schema::Bool(true)),
            "the innermost synthesized member must not carry unevaluatedProperties: true"
        );
    }

    #[test]
    fn authored_boolean_closure_survives_inlining() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `A` explicitly authors `unevaluatedProperties: false` without a type. The
        // visitor writes indistinguishable booleans as marking state, so the authored
        // assertion is restored from the pre-visit snapshot: the merged plain use must
        // keep rejecting `{"key":"v","extra":"v"}`.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": { "$ref": "#/definitions/A" },
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            },
            "definitions": {
                "A": {
                    "properties": { "key": { "type": "string" } },
                    "unevaluatedProperties": false
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        let unevaluated_properties = a_site
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "an authored boolean closure is restored onto the merged site"
        );
    }

    #[test]
    fn composed_chains_inherit_the_target_annotations() {
        use vector_config_common::schema::visit::Visitor as _;

        // `B` references `A` with a sibling bound and no description of its own: the
        // inlined plain use must still document `A`'s description, the way reference
        // expansion inherited it.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_plain": { "$ref": "#/definitions/B" },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "description": "the A description",
                    "properties": { "key": { "type": "string" } }
                },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .and_then(|site| site.as_object())
            .expect("the b_plain property should be a schema object");
        assert_eq!(
            b_site
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.description.as_deref()),
            Some("the A description"),
            "the inlined chain inherits the target's documentation"
        );
    }

    #[test]
    fn wildcard_descriptions_ride_with_the_validation_member() {
        use vector_config_common::schema::visit::Visitor as _;

        // The site's `additionalProperties` and its wildcard description both concern the
        // same schema resource: once the validation moves into the composition member,
        // the description must follow, or docs generation aborts for the missing
        // wildcard description.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": {
                    "$ref": "#/definitions/A",
                    "minProperties": 0,
                    "additionalProperties": { "type": "string" },
                    "_metadata": { "docs::additional_props_description": "any string value" }
                },
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        let description = site_member(a_site)
            .and_then(|site| site.extensions.get("_metadata"))
            .and_then(|metadata| metadata.get("docs::additional_props_description"))
            .and_then(|value| value.as_str());
        assert_eq!(
            description,
            Some("any string value"),
            "the wildcard description rides with the member owning additionalProperties"
        );
    }

    #[test]
    fn shadowed_member_defaults_are_suppressed() {
        use vector_config_common::schema::visit::Visitor as _;

        // The site's `default: null` overrides the referent's object default. Members
        // resolve independently in the docs pipeline, so the composed member must not
        // carry the shadowed default -- it would document `key` with the old value.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": { "$ref": "#/definitions/A", "minProperties": 0, "default": null },
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "required": ["key"],
                    "default": { "key": "old" }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        assert!(
            composition_member(a_site)
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.default.as_ref())
                .is_none(),
            "the composed member does not carry the shadowed default"
        );
        assert_eq!(
            a_site
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.default.as_ref()),
            Some(&serde_json::json!(null)),
            "the site's own overriding default stays in place"
        );
    }

    #[test]
    fn inherited_member_defaults_survive() {
        use vector_config_common::schema::visit::Visitor as _;

        // The site supplies no default of its own: the referent's default reaches the
        // wrapper through the metadata merge and must survive on the member too, so
        // consumers that keep only the members still document it.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": { "$ref": "#/definitions/A", "minProperties": 0 },
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "required": ["key"],
                    "default": { "key": "old" }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        assert_eq!(
            composition_member(a_site)
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.default.as_ref()),
            Some(&serde_json::json!({ "key": "old" })),
            "an inherited default survives on the composed member"
        );
    }

    #[test]
    fn authored_site_openness_survives_composition() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // The site explicitly authors `unevaluatedProperties: true`: the composition
        // must not turn that openness into closure, or `{"key":"v","extra":"v"}` is
        // rejected where the parent kept the site open.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": {
                    "$ref": "#/definitions/A",
                    "minProperties": 0,
                    "unevaluatedProperties": true
                },
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        let unevaluated_properties = a_site
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_ne!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "an explicitly open site must not become closed by the composition"
        );
    }

    #[test]
    fn alias_defaults_reach_the_composed_member() {
        use vector_config_common::schema::visit::Visitor as _;

        // The alias's default differs from the target's and gap-fills the wrapper.
        // Consumers that keep only the `allOf` members must still see the effective
        // default, so it moves onto the member instead of being dropped.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_plain": { "$ref": "#/definitions/B" },
                "b_opt": {
                    "oneOf": [
                        { "type": "null" },
                        { "$ref": "#/definitions/B", "minProperties": 0 }
                    ]
                }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "required": ["key"],
                    "default": { "key": "target" }
                },
                "B": {
                    "$ref": "#/definitions/A",
                    "default": { "key": "alias" }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let branch = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_opt"))
            .and_then(|b_opt| b_opt.as_object())
            .and_then(|b_opt| b_opt.subschemas.as_ref())
            .and_then(|subschemas| subschemas.one_of.as_ref())
            .and_then(|one_of| one_of.get(1))
            .and_then(|schema| schema.as_object())
            .expect("the non-null branch should exist");
        assert_eq!(
            composition_member(branch)
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.default.as_ref()),
            Some(&serde_json::json!({ "key": "alias" })),
            "the effective alias default reaches the composed member"
        );
    }

    #[test]
    fn referent_authored_closure_survives_composition() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // The site is explicitly open, but the referenced definition explicitly closes:
        // the composed member must keep the referent's authored `false`, or extra keys
        // the reference rejected become valid.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": {
                    "$ref": "#/definitions/A",
                    "minProperties": 0,
                    "unevaluatedProperties": true
                },
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "unevaluatedProperties": false
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let a_site = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("a_plain"))
            .and_then(|site| site.as_object())
            .expect("the a_plain property should be a schema object");
        assert_eq!(
            composition_member(a_site)
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false)),
            "the referent's authored closure survives on the composed member"
        );
    }

    #[test]
    fn authored_closure_survives_through_reference_chains() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // An open site inlines `B`, which references the explicitly closed `A`: the
        // nested member must keep `A`'s authored `false`, or extra keys the reference
        // rejected become valid.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_site": {
                    "$ref": "#/definitions/B",
                    "minProperties": 0,
                    "unevaluatedProperties": true
                },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "unevaluatedProperties": false
                },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let nested = composition_member(
            actual_schema
                .schema
                .object
                .as_ref()
                .and_then(|object| object.properties.get("b_site"))
                .and_then(|site| site.as_object())
                .expect("the b_site property should be a schema object"),
        )
        .subschemas
        .as_ref()
        .and_then(|subschemas| subschemas.all_of.as_ref())
        .and_then(|all_of| all_of.first())
        .and_then(Schema::as_object)
        .expect("the nested chain member should exist");
        assert_eq!(
            nested
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false)),
            "the nested member keeps the chain target's authored closure"
        );
    }

    #[test]
    fn composed_tags_are_removed_from_the_output() {
        use vector_config_common::schema::visit::Visitor as _;

        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "d1": { "$ref": "#/definitions/D" },
                "d2": { "$ref": "#/definitions/D" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "unevaluatedProperties": false
                },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 },
                "D": {
                    "type": "object",
                    "properties": {
                        "site_prop": { "$ref": "#/definitions/B", "minProperties": 0 }
                    }
                },
                "E1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "E2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let serialized =
            serde_json::to_string(&actual_schema).expect("the schema should serialize");
        assert!(
            !serialized.contains("_composed_from"),
            "composition tags must not leak into the generated schema"
        );
    }

    #[test]
    fn authored_closure_survives_repeat_visits() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `D` is visited twice, and its site inlines `B` -> `A` (authored `false`): the
        // second visit's unmark pass clobbers the restored closure, so it is applied
        // again in the final pass.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "d1": { "$ref": "#/definitions/D" },
                "d2": { "$ref": "#/definitions/D" },
                "e1": { "$ref": "#/definitions/E1" },
                "e2": { "$ref": "#/definitions/E2" }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "unevaluatedProperties": false
                },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 },
                "D": {
                    "type": "object",
                    "properties": {
                        "site_prop": { "$ref": "#/definitions/B", "minProperties": 0 }
                    }
                },
                "E1": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] },
                "E2": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let nested = actual_schema
            .definitions
            .get("D")
            .and_then(|d| d.as_object())
            .and_then(|d| d.object.as_ref())
            .and_then(|object| object.properties.get("site_prop"))
            .and_then(|site| site.as_object())
            .and_then(|site| site.subschemas.as_ref())
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.last())
            .and_then(Schema::as_object)
            .and_then(|b_composed| b_composed.subschemas.as_ref())
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.first())
            .and_then(Schema::as_object)
            .expect("the nested chain member should exist");
        assert_eq!(
            nested
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false)),
            "the chain target's authored closure survives repeat visits"
        );
    }

    #[test]
    fn already_expanded_definitions_copy_clean_members() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `P`'s property resolves `B` first, replacing its `$ref` with a synthesized
        // `allOf`; the root's later plain use merges that already-expanded definition.
        // The copied members must be cleaned of marking state, or their
        // `unevaluatedProperties: true` evaluates every key and defeats the outer
        // closure.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "p": { "$ref": "#/definitions/P" },
                "a_plain": { "$ref": "#/definitions/A" },
                "b_plain": { "$ref": "#/definitions/B" },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 },
                "P": {
                    "type": "object",
                    "properties": { "b": { "$ref": "#/definitions/B" } }
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_plain = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .and_then(|site| site.as_object())
            .expect("the b_plain property should be a schema object");
        let member = b_plain
            .subschemas
            .as_ref()
            .and_then(|subschemas| subschemas.all_of.as_ref())
            .and_then(|all_of| all_of.first())
            .and_then(Schema::as_object)
            .expect("the copied member should exist");
        assert_ne!(
            member
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(true)),
            "copied members from an already-expanded definition carry no unevaluatedProperties: true"
        );
        assert_eq!(
            b_plain
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false)),
            "the outer closure stays authoritative over the copied conjunction"
        );
    }

    #[test]
    fn authored_closure_keeps_scalar_bound_targets_eligible() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `A` is not markable by type or subschemas and carries scalar bounds, but its
        // authored `unevaluatedProperties: false` is object closedness: excluding it
        // from isolation leaves the optional use a live reference whose unmark opens
        // the shared definition.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "a_plain": { "$ref": "#/definitions/A" },
                "a_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/A" }] }
            },
            "definitions": {
                "A": {
                    "properties": { "key": { "type": "string" } },
                    "minLength": 1,
                    "minProperties": 1,
                    "unevaluatedProperties": false
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let Schema::Object(shared_a) = actual_schema
            .definitions
            .get("A")
            .expect("the A definition should exist")
        else {
            panic!("the A definition should be a schema object");
        };
        let unevaluated_properties = shared_a
            .object
            .as_ref()
            .and_then(|object| object.unevaluated_properties.as_deref());
        assert_eq!(
            unevaluated_properties,
            Some(&Schema::Bool(false)),
            "a scalar-bound target with authored closure stays eligible for isolation"
        );
    }

    #[test]
    fn authored_openness_defeats_type_inference_through_chains() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `A` is an object schema that explicitly permits extra keys: the reference
        // chain must not infer closure from its type alone, or the inlined plain `B`
        // rejects `{"key":"v","extra":"v"}` the parent accepted.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_plain": { "$ref": "#/definitions/B" },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "unevaluatedProperties": true
                },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_plain = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .and_then(|site| site.as_object())
            .expect("the b_plain property should be a schema object");
        assert_ne!(
            b_plain
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false)),
            "an authored-open chain target keeps the inlined site open"
        );
    }

    #[test]
    fn target_annotations_flow_through_composed_chains() {
        use vector_config_common::schema::visit::Visitor as _;

        // `A`'s `_metadata["docs::warnings"]` must reach the inlined plain `B` use:
        // reference expansion inherited it, and consumers read warnings from the
        // wrapper, not from the members.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_plain": { "$ref": "#/definitions/B" },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            },
            "definitions": {
                "A": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "_metadata": { "docs::warnings": ["deprecated"] }
                },
                "B": { "$ref": "#/definitions/A", "minProperties": 0 }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_plain = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .and_then(|site| site.as_object())
            .expect("the b_plain property should be a schema object");
        assert_eq!(
            b_plain
                .extensions
                .get("_metadata")
                .and_then(|metadata| metadata.get("docs::warnings")),
            Some(&serde_json::json!(["deprecated"])),
            "the target's annotation extensions reach the inlined site"
        );
    }

    #[test]
    fn chain_closure_survives_open_intermediate_hops() {
        use vector_config_common::schema::{Schema, visit::Visitor as _};

        // `B` is explicitly open beside its reference to the closing object `A`: the
        // chain check must not stop at `B`'s openness -- `A`'s closure still arrives
        // through resolution, so the inlined use keeps rejecting extra keys.
        let mut actual_schema = as_schema(json!({
            "type": "object",
            "properties": {
                "b_plain": { "$ref": "#/definitions/B" },
                "b_opt": { "oneOf": [{ "type": "null" }, { "$ref": "#/definitions/B" }] }
            },
            "definitions": {
                "A": { "type": "object", "properties": { "key": { "type": "string" } } },
                "B": {
                    "$ref": "#/definitions/A",
                    "minProperties": 0,
                    "unevaluatedProperties": true
                }
            }
        }));

        let mut visitor = DisallowUnevaluatedPropertiesVisitor::default();
        visitor.visit_root_schema(&mut actual_schema);

        let b_plain = actual_schema
            .schema
            .object
            .as_ref()
            .and_then(|object| object.properties.get("b_plain"))
            .and_then(|site| site.as_object())
            .expect("the b_plain property should be a schema object");
        assert_eq!(
            b_plain
                .object
                .as_ref()
                .and_then(|object| object.unevaluated_properties.as_deref()),
            Some(&Schema::Bool(false)),
            "the chain target's closure arrives past the open intermediate hop"
        );
    }
}
