# Plan: HTML pages with the KDF Reloaded API reference

**Status:** planning (to be discussed; nothing is built, and the open questions of section 9 come first) — **Last reviewed:** 2026-12-22

> **Context:** written 2026-12-22. From KDF Reloaded 0.6.0 on, the RPC API of
> KDF Reloaded differs from the API of other implementations in more places
> than before (see the first chapter of
> [`RELOADED_VS_GLEEC.md`](../../RELOADED_VS_GLEEC.md)). A wallet developer
> needs one place that says what a KDF Reloaded node accepts and answers.

## 1. Why

Today the description of the API is spread over several places:

- the public Komodo DeFi Framework API reference, which describes another
  implementation;
- [`RELOADED_VS_GLEEC.md`](../../RELOADED_VS_GLEEC.md) and
  [`docs/API_REFERENCE_DEVIATIONS.md`](../API_REFERENCE_DEVIATIONS.md), which
  list where KDF Reloaded differs;
- [`CHANGELOG.md`](../../CHANGELOG.md), which lists what changed in each
  release;
- the CRD chapters, which bind the behavior but are written for the people who
  build the node.

A developer has to combine these to learn the request and the answer of one
method. New members, new swap states and new errors are added with every
release, so the distance to the public reference grows. This plan proposes
HTML pages that describe the API of KDF Reloaded itself, one page per method.

## 2. Decisions the reference shows

These decisions are made. The reference states each of them on its
introduction page, and each method page follows them. They are recorded in
the plan [`mmrpc-v2-completion`](mmrpc-v2-completion.md) (Part 2).

1. **Unknown members inside `params` are accepted and ignored.** In a request
   with `mmrpc: "2.0"`, a member inside `params` that the method does not know
   is ignored without an error. Only the request envelope is strict. A client
   built for a later version keeps working against an older node.
2. **A new versioned form keeps the legacy members unchanged inside
   `params`.** The members have the same names, types and defaults as in the
   legacy form.
3. **The versioned `order_status` answers the legacy object unchanged under
   `result`.**
4. **Typed errors for all methods.** Every failure of a versioned form has an
   `error_type`, an `error_data` and an HTTP status.
5. **All method groups get versioned forms.** The methods that stay
   legacy-only by decision are named in the plan above; the reference marks
   them as such.

## 3. Scope

In scope:

- every method that the node routes: the versioned methods with their `task::`,
  `stream::`, `gui_storage::`, `lightning::` and `experimental::` groups, and
  the legacy methods;
- the common structures: the request envelope, the number forms, the error
  envelope, the order objects, the events and states of a legacy swap and of a
  swap of version two, and the statuses of a task;
- the event streams;
- an introduction with the decisions of section 2, the compatibility policy
  and the way a page marks a change.

Not in scope of the first version, and open in section 9:

- the settings of `MM2.json` and the keys of the coins file;
- the messages between nodes;
- a translation.

## 4. Structure of a method page

Each method has one page with the same parts in the same order.

1. **Name and surfaces.** The method name, whether it has a versioned form, a
   legacy form and a task form, and the release that added each.
2. **Request.** One table of the members: name, type, required or optional,
   default, the release that added the member. For a method with both forms,
   the versioned and the legacy request side by side.
3. **Response.** The same table for the answer, and where the versioned and
   the legacy answer differ.
4. **Errors.** One row per `error_type`: the kind of `error_data`, the HTTP
   status and when the error is answered. The error body of the legacy form.
5. **States.** For a task method, its statuses and what each of them asks from
   the client. For a swap method, the events an answer can hold, with a link
   to the common page of swap events.
6. **Differences from GLEEC KDF.** What differs, and the setting that restores
   the other behavior where one exists, with a link to
   [`docs/GLEEC_COMPATIBILITY.md`](../GLEEC_COMPATIBILITY.md).
7. **Examples.** One request and its answer for the usual case, and one for
   the most common error.
8. **Changes.** A short list by release, with breaking changes marked.

## 5. Source of truth

| Source | What it decides |
| --- | --- |
| The code of the release | What the node accepts and answers. Where a page and the code differ, the page is wrong. |
| The CRD chapters | What the node is meant to do, and why. A page takes its wording of rules and limits from the chapter that binds the method. |
| `RELOADED_VS_GLEEC.md`, `docs/API_REFERENCE_DEVIATIONS.md` | Every statement about another implementation. A page states a difference only when one of these documents or a CRD chapter already states it. |
| `CHANGELOG.md` | The release in which a member, an error or a state appeared. |

Two rules follow from the project's clean-room process:

- A page is written from this repository alone. It takes no text and no
  example from the source code of another implementation.
- The text of the public Komodo API reference is not copied. Whether and how a
  page may link to it is a question of section 9.

## 6. How it stays current

1. **One source file per method.** The pages are generated from source files
   in the repository, one per method, so that a change of a method and the
   change of its page are one diff.
2. **The same PR updates the page.** A PR that changes a request, an answer,
   an error or a state changes the source file of the method too, as it
   already changes the CRD chapter, the changelog and the comparison document.
3. **A check in CI.** A test compares the method names the node routes with
   the source files, in both directions, and fails for a method without a page
   and for a page without a method. A second step can compare the error names
   of a method with its page.
4. **Pages per release.** The pages of a release are built from its tag and
   kept. A further set follows the development branch and is marked as
   unreleased.

## 7. Hosting

Three options, none decided:

- **Pages of the project's repository.** A workflow builds the pages and
  publishes them from the repository. No such workflow exists today.
- **A repository of its own.** The pages are built here and pushed to a second
  repository that only serves them.
- **A release artifact.** Each release carries the pages as an archive, with
  no hosted site.

## 8. Work packages

1. The decisions of section 9.
2. The source format, the generator and the CI check, with the introduction
   page and the common structures.
3. The methods of swaps and orders, which change most between releases.
4. Coin activation, wallet and withdraw methods.
5. The remaining groups.
6. The hosting and the build per release.

Each package is one PR or a short series. Packages 3 to 5 need no code change
of the node.

## 9. Open questions

1. **Hosting.** Which option of section 7?
2. **Generator.** A static-site generator that is already packaged for the
   project's toolchain, or a small script of the project's own?
3. **Full pages or differences only.** Does each page describe its method in
   full, so that the reference stands alone, or does it describe only what
   differs from the public Komodo API reference and link there for the rest?
   This plan assumes full pages.
4. **Links to the public reference.** May a page link to the page of the same
   method in the public Komodo API reference?
5. **First release.** Do the pages start with 0.6.0, or are earlier releases
   described too?
6. **Settings and coins file.** Do the settings of `MM2.json` and the keys of
   the coins file belong to this reference, to a second one, or stay in the
   existing documents?
7. **Examples.** Are the examples written by hand, or recorded from a node in
   the test lab and then checked by a test?
8. **Errors of the legacy forms.** Decision 4 is read here as a rule for the
   versioned forms, with the legacy error body described as it is. Is that
   the intended reading?
9. **Order of the groups.** Is the order of section 8 right, with swaps and
   orders first?
10. **The error redesign.** The plan
    [`rpc-error-redesign`](rpc-error-redesign.md) can change error names
    later. Does the reference wait for it, or describe the errors as they are
    and mark the change when it comes?

## 10. Related plans

- [`mmrpc-v2-completion`](mmrpc-v2-completion.md): the versioned forms and the
  decisions of section 2.
- [`rpc-api-reference-wire-parity`](rpc-api-reference-wire-parity.md): the
  comparison of every method with the public reference; its inventory can
  serve the CI check of section 6.
- [`rpc-error-redesign`](rpc-error-redesign.md): one error vocabulary for the
  versioned surface.
