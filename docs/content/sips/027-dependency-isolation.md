title = "SIP 027 - Dependency isolation"
template = "main"
date = "2026-09-02T00:00:00Z"
---

Summary: Enable dependency capabilities that are independent of the parent component.

## Context

Spin component dependencies want to be able to access resources such as configuration variables, databases, and remote APIs.
However, until recently, the component model has enforced that if a composition imports an interface, then those
imports are indistiguishable: all imports of, say, the `spin:sqlite/sqlite` interface get the exact same
host implementation.

The component model has now added an "implements" feature, which allows a component (for our purposes, a composition)
to import an interface under a different name:

```
world w {
    import my-db: spin:sqlite/sqlite;
}
```

The host must mark the interface as `named_imports` in `wasmtime::component::bindgen!`: this generates additional,
parallel `Host` traits which are the same as the normal host traits with an extra ID parameter (roughly, the name
under which the guest imported the interface).

## How does this help?

Consider a situation where a primary component wants to access the `finance` database, and a dependency
wants to access the `customer` database:

```toml
# hypothetical
[component.shop]
sqlite_databases = ["finance"]
[component.shop.dependencies]
"customer:customer/account" = { path = "...", capabilities = { sqlite_databases = ["customer"] } }
```

The naive composition graph looks like this. Note how the host sees only one import of the interface.

```
{----------------------- Wasm binary -------------------}

[ main comp  ] <---
                   \
                    --- [ import spin:sqlite/sqlite ]
                   /
[ dependency ] <---
```

The idea is the during composition, we generate a nemed import of `spin:sqlite/sqlite`, and plug
that onto the dependency:

```
{--------------------- Wasm binary -----------------}           {-------- synthesised by Spin --------}

[ main comp  ] <--- [ import spin:sqlite/sqlite ]

[ dependency ] <--- [ import spin:sqlite/sqlite ] <-- PLUG IN -- [ import custo: spin:sqlite/sqlite ]
```

Now the host sees separate named and unnamed imports of the interface.

> Note that the _dependency_ is not aware of the named import. As far as the dependency is concerned,
> it's still importing `spin:sqlite/sqlite`. The named import is a composition-time artefact which
> is outside what the dependency can know.

The host can now distinguish the dependency's import from the primary component's import, and can
apply different validation rules to each.

> In principle, the host could supply completely different implementations to each. That's not useful
> here: Spin only cares about restricting access.

We can do this by extending the behaviour of the existing capabilities code. Currently, the capabilities
code is limited to composing a deny adapter onto a dependency import. The new behaviour would be, for each
interface:

* Is there an isolated capability for the interface? If so, compose a named import onto the interface. Otherwise:
* Is there an inherit specified for the interface? If so, do nothing (as today). Otherwise:
* Compose the deny adapter onto the interface (as today).

## Which interfaces do we isolate?

In principle we could support isolation for all interfaces, but we have a lot of those
and my enthusiasm is finite. The prototype:

* Supports it for all "latest in Spin 4.3" interfaces (except as noted below)
  * WASI 0.3
  * Spin KV 3
  * Spin MQTT 3
  * Spin MySQL 3
  * Spin Postgres 4
  * Spin Redis 3
  * Spin SQLite 3
  * Spin Variables 3
* Does not support it for older interfaces which are "less maintained":
  * WASI 0.2
  * WASI 0.3 RC
  * WASI KV, WASI Runtime Config (experimental standards that appears dormant)
  * Spin LLM (needs a rethink or to be replaced with "use network APIs")
  * Spin APIs other than those listed above (SDKs no longer target these)

However, the way the adapter works would create named imports for the older interfaces
regardless.  So we need to either:

* Implement named imports for the remaining interfaces; or
* Create a new capability->interfaces map that parallels the allow/deny map

The ideal would be to implement named imports but this may be quite tedious
and will involve touching a lot of ancient code.

## Named imports and capability sets

The actual name of the named import doesn't matter: it is a private contract between the capabilities
composer and the host trait. What matters is that Spin must be able to map the import name - which is,
roughly, what we get at the host trait - to a capability set defined in the manifest. 

### Forgery consideratinns for import naming

If the naming convention is deterministic (which is desirable because it means
lockfiles are reproducible), then components in a dependency graph can forge
named imports to gain access to the permission set of another element of the graph.
The scenarios are:

* A dependency with capabilities has a named import that would coincide with a
Spin one. We will need to deny-adapt all named imports of Spin interfaces before
creating our own named imports.

* A dependency with `inherit_configuration` has a named import that coincides with
another dependency in the same graph. Current inheritance would allow-list the
named import because it operates on interfaces: we will need to deny named imports
even when inheritance is "all".

* A main component has a named import that coincides with one of its dependencies.
We will need to deny those too. This is new: the plumbing for deny-adapting
the main component does not currently exist.

> The POC does the first measure; it does not do the other two.

### Naming strategies

There are several possible strategies for generating names:

1. GUIDs: these have the disadvantage of resulting in non-deterministic lockfiles
2. Digests: these will work: they require the capabilities associated with each digest
   to be retained separately
3. Reversible encoding of the capability: I like that this is debuggable but oof
   the idea of coming up with a reversible kebab-encoding of a map involving arbitrary strings
   and globs does not spark joy
4. Sequence number: these should be deterministic, although I am not sure if there is stuff
   with maps that might cause surprises.

I have used both the sequence number and digest approach in a proof of concept, and both
seem to work. I currently have the keys dependency-scoped: that is, a key for the capabilities
of the `foo` dependency, a key for the capabilities of the `bar` dependency, etc.

But because a dependency can have multiple outbound interfaces, we will need to further
distinguish named imports by interface (note: capability is not sufficient for this, as a
dep may import multiple interfaces covered by the same capability).  We therefore end up with:

* capability set key (CSK): identifies a specific capability set (`foo`'s capabilities, `bar`'s capabilities)
* named import key: identifies a specific named import (`foo`'s import of `spin:postgres`)

### Mapping from import name to capabilities

The host trait will receive the _named import key_.  Therefore, it must be possible to derive
the capability set key from the named import key (as the capability set key is what we use to
look up capability sets).

Because the CSKs are not reversible, we will need to maintain a separate
map of CSKs to capability sets. The flow here is something like:

* When loading a component, generate a CSK for each dep, and record this in the lockfile.
* When composing a component, pass the CSKs into the composition engine to generate the named imports.
  * This applies whether precomposing for `registry push` or "we're doing it live" composition in the trigger
  * This should mean than everything Just Works TM for running applications from OCI
* Each factor can access the CSK-to-capability set map during `configure_app`, and should record
  the mappings that interest it
  * During instance building, the factor can grab the map for the current component from its saved app state
    and stash them in the instance state 

With this in place, when the factor handles an import via its named import host trait:

* It derives the CSK from the named import key (received via the trait method)
* It looks up the CSK in the instance state, and gets the capability set
* It verifies access against that capability set (instead of against the primary component capabilities)
  * This is the exact same behaviour as normal access validation, just against a different list.
    It returns the same errors etc.

The factor will also need to verify CSK-map capabilities just as it does for base-set capabilities
(e.g. labels are defined in the runtime config). (The prototype does not currently do this!)

> An alternative approach is to have a per-dependency instance state, which is potentially
> tidier if the named import host simply looks up the sub-instance-state and invokes that
> as if it were a host. However this results in challenges around resource sharing (e.g. does
> a dependency use the same connection pool as its parent). My current feeling is that this
> isn't worth it but I'm happy to be talked around.

Some of this is a little more fiddly with `allowed_outbound_hosts` because we need to talk to another
factor for verification, but it still works out (terms and conditions apply: see below).

### Resource tables, connection pools and other limited resources

In the prototype, a factor has a single set of resources per `InstanceState` (e.g. a resource
table, connection pool, etc.), shared between the main component and all its dependencies.
(This is the same behaviour as the current inheritance model.)

This does mean a greedy dependency can use up a parent's resources.  The alternative is, as noted
above, to create an entirely separate `InstanceState` with separate tables, pools, etc., which
we could do but I am not sure it is worth it.

### Precomposed distribution trust considerations

In precomposed OCI scenarios, the binaries are already equipped with named imports
for their capabilities, and the lockfile contains the mapping from CSKs to permissions.
The happy path for this works in the POC.

Obviously, it is possible to create binaries whose named imports mimic a Spin precomposition,
and to synthesise a lockfile with CSKs that match those forged imports. Consumers of OCI
applications therefore cannot rely on claims that "oh the banking URL is only ever accessed
by the `make-deposit` dependency, certainly not by the `steal-all-the-moneys` dependency."
It is all one binary by this point, all one trust boundary.

This needs to be called out in documentation: I don't believe there's anything we can do
in Spin to provide additional assurances.

## Setting up the named import host traits

To set up the named import host traits, we will add a `named_imports` section to the `spin_world`
`wasmtime::component::bindgen!` macro. This creates a parallel set of host traits to the normal
ones, identical except for an extra "named import ID" parameter.

Linking these is, unfortunately, a bit of a pain, because linking requires the names of the imports,
which of course we don't know statically.  The way I have tried this is adding a new `Factor` trait
method, `register_named_imports`. This must be called for each component: we can do this during
pre-instantiation.

> An alternative approach would be to predict the named import keys from the CSKs in the `LockedApp`,
> and link those directly. This would avoid the need to have the parsed `Component` at link time.
> But it would still need the `LockedApp`, and therefore still need a separate factor method.
> (Or maybe we could add a linker to the `ConfigureAppContext`? It all seems much of a muchness.)

## Wait, you promised me terms and conditions

Spin doesn't implement the WASI interfaces: instead it hands off to the `wasmtime_wasi` and
`wasmtime_wasi_http` crates. So the standard pattern can't work.  However, Wasmtime 50 will
bring in named import support for the core WASI structures and traits. So `factor-wasi` and
`factor-outbound-http` will do things a little differently from other factors.

There remains a footgun with outbound HTTP. Both parent and dependency must reference
`wit-bindgen` as follows:

* `wit-bindgen` crate version 0.63 or above
* the `async-spawn` feature must be set

Similar restrictions will apply to other languages, e.g. using the CLI bindings generator.

(The behaviour otherwise is that outbound HTTP stalls - just hangs forever -
rather than failing in an informative way. Unfortunately, there's not much we can do
about this. But upstream devs are aware.)

## Manifest syntax

The current proof of concept proposes a `capabilities` field on dependencies, a sibling of `inherits_configuration`.
So at a TOML level a dev could specify both. However, a capability can't both inherit _and_
be isolated. For now, the POC says setting both is an error.

I considered having the isolated capabilities as an alternative value for `inherit_configuration`,
similar to `true` and `false`, but the naming doesn't fit - they are not inheriting
anything!

A possible plan is for `capabilities` (or whatever) to be the long term name, with a more flexible
syntax e.g.

```toml
# THOUGHT EXPERIMENT
capabilities = {}                   # no capabilities
capabilities = "inherit"            # inherit all
capabilities = { foo = "inherit", bar = "inherit" }          # inherit specified
capabilities = { foo = ["default", "spork"], bar = ["baz"] } # isolated
```

This would allow for safe mixing of inheritance and isolation in the manifest,
and would unify the syntax so there was only one place for all
dependency capability decisions. The inherit-many is wordier than the current syntax in
this idea though.  It depends on how prevalent we expect inheritance to be compared
to isolation.

My proposal for the initial drop is the separate field as in the POC:

```
"d1" = { inherit = ... }  # okay
"d2" = { capabilities = ... }  # okay
"d3" = { inherit = ..., capabilities = ... }  # CRIMES
```

## Other considerations

### Files

The current proof of concept allows a dependency to list files?  This appears to work
correctly locally, but will likely require further work on the OCI implementation.

### Mixing inheritance and custom capabilities

The current proof of concept applies _either_ inheritance _or_ custom capabilities
during composition. We should consider if we want to allow mixing, e.g. if a
parent wants to isolate the dep's storage and network permissions, but inherit
variables or environment variables. (My guess is that this will not be a common
requirement.)

### Targets / host requirements

Specifying custom capabilities will be a change to the manifest and require runtime
support. We will need to declare a hostreq for it so that devs get warnings when
using it when targeting hosts that don't yet have it. (The OCI lockfile is
generally "ignore unknown fields," but we can't have that happen for capabilities.
I have a feeling that an `Exact` serialisation will fail to deserialise to an
older version of the enum but best to hostreq it and get a hopefully cleaner error.)
