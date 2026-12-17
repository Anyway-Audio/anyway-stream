# Trademark policy

> **Draft: to be reviewed by counsel.** Not yet in force as written. Nothing here is legal advice; where this page and a signed agreement or the licence differ, those govern.

The code of Paradiso is free software under its licence (see
[LICENSE](LICENSE)). That licence covers copyright; it gives no right to the
project's names, as section 7(e) of the AGPL allows. This page says how the
names may be used. Its aim is simple: a name of this project on a product
should mean something true, and "compatible" should mean a product people
can control openly.

## The names

These names, and names confusingly like them, are used by Chase Fiore for
three projects that fit together:

- **Paradiso**: AES67 audio over IP (this project);
- **Primo Mobile** (and **Primo**, when it means that project): AES70
  device control (https://github.com/TheChaseFiore/primo-mobile);
- **Cielo**: patching, built on both (https://github.com/TheChaseFiore/cielo).

None is a registered trademark at the time of writing. There is no logo.

## What anyone may do

Without asking:

- **Refer to the projects truthfully:** "built with Paradiso", "uses the
  Primo Mobile crates", "tested against Cielo 0.1", in documentation,
  articles, talks, product descriptions and comparisons.
- **Pass on unchanged copies** (source or packages, as published) under
  their own names.
- **Name a changed version or fork** by a name of its own, and say what it
  is: "based on Paradiso". A changed version that is published or shipped
  does not use a project name as its own name, so that nobody mistakes it
  for the original.
- Use the names in the names of crates, packages or repositories that work
  with the projects (for example `paradiso-something` for an add-on), as
  long as the description says it is not part of the project.

## "Paradiso compatible", and the other names alike

A product, device or program may say it is "<Name> compatible" ("Paradiso
compatible", "Primo Mobile compatible", "Cielo compatible", or "works with
<Name>") only while all of these are true:

1. **It interoperates over the open standard.** It works with the named
   project over the open standard it implements (AES67 for Paradiso;
   AES70 over OCP.1 for Primo Mobile; AES67 for the audio and AES70 for the
   patching for Cielo), as published, without a private extension or
   gateway that the project does not have; and it has been tried with a
   released version of the project, which the claim names on request.
2. **It stays openly controllable.** Every function that the claim is
   about can be found and controlled by any AES70 controller, from any
   maker, over the standard protocol: no approved-controller list, no key,
   account, paid unlock or subscription to reach it, and no lock that the
   product's owner cannot lift. Access control that the product's owner
   sets (passwords, AES70 secure sessions) is fine.
3. **It does not imply endorsement.** It does not say or suggest that the
   project or Chase Fiore makes, certifies, endorses or supports the
   product, unless a written agreement says so. "Compatible with" is a
   claim of the product's maker, and the maker answers for it.
4. **It is true now.** If the product stops meeting these conditions, for
   example after a firmware update, the claim is withdrawn from new
   material and products.

A commercial licence ([COMMERCIAL.md](COMMERCIAL.md)) does not by itself
give the right to these claims; the same conditions apply.

## Everything else

Any other use (a name in a product's or company's own name, a name in a
domain name, merchandise) needs permission first: ask as
[COMMERCIAL.md](COMMERCIAL.md) describes, through GitHub. Report a use that
seems to break this policy the same way.
