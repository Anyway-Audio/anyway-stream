# Commercial licences

> **Draft, pending legal review.** Nothing here is legal advice; where this
> page and a signed agreement or the licence differ, those govern.

Anyway Stream is licensed under the GNU Affero General Public License, version 3 or
later (AGPL-3.0-or-later; see [LICENSE](LICENSE) and
[docs/licensing.md](docs/licensing.md)), from the next release on. Versions already published keep the
licence they were published under. Most users need nothing more than that
licence.

For a product that cannot meet the AGPL's terms (for example, firmware whose
source cannot be published), the copyright holder, Chase Fiore, may grant a
**commercial exception**: a separate licence, normally for a fee, to use
Anyway Stream on other terms. Because every contribution comes in under the
project's Contributor Licence Agreement ([CLA.md](CLA.md)), all of
Anyway Stream's own code can be offered this way.

**A commercial licence for Anyway Stream covers Anyway Stream's own code only.** It
does not cover Anyway Control, Anyway Route, or any other code Anyway Stream uses: each of
those has its own licence, and its own commercial exception where one is
offered, agreed separately.

## Conditions

The conditions of each commercial licence are the copyright holder's to set,
case by case. They exist so that a closed product still keeps the network
open. As an example, and not a promise of what any agreement will say, a
licence may require that the product, where each applies to it:

- **gives back its changes to Anyway Stream's own code:** changes the product
  makes to Anyway Stream itself are published openly as source under
  AGPL-3.0-or-later, and offered to the project under its Contributor
  Licence Agreement (not only offered privately); only the product's own
  code stays closed;
- **keeps its media open:** its AES67 and SMPTE ST 2110-30 streams can be
  found and received by any standard receiver, through standard discovery
  (SAP, SDP over RTSP or DNS-SD), with no encryption or pairing that only
  its maker's gear can meet;
- **keeps all its control open:** the product's audio, routing, monitoring
  and control functions in normal operation can be found and controlled
  over AES70 by any AES70 controller, from any maker, without a key,
  account, approved-controller list or fee; access control that the
  product's owner sets (passwords, AES70 secure sessions) is fine; firmware
  updating and factory service tools may stay the maker's own, as long as
  they cannot turn the open control off;
- **does not wall in a controller:** a controller or patching product
  built on Anyway Control or Anyway Route controls any conforming AES70 device, not
  only its maker's;
- **has no feature locks:** no function built on Anyway Stream is held back behind
  a paid unlock, a licence key or a subscription;
- **publishes its interoperability:** the stream formats, AES70 objects and
  any extensions it uses are documented publicly, so that other products can
  work with it;
- follows [TRADEMARKS.md](TRADEMARKS.md) in how it names Anyway Stream;
- and anything else the copyright holder asks for, such as fees, terms and
  reporting.

A commercial licence covers the versions and the product it names. It does
not change the AGPL licence that everyone else has, and it does not make
the product's maker a contributor or give it any say over the project.

## How to ask

By email or through GitHub.

- **Email** [licensing@anyway.audio](mailto:licensing@anyway.audio),
  saying who you are and that you would like to talk.
- **Open a discussion** in the **Commercial Licensing** category of this
  repository's
  [Discussions](https://github.com/Anyway-Audio/anyway-stream/discussions),
  saying who you are and that you would like to talk. Put no confidential
  detail there: it is public. The maintainer answers there and arranges a
  private conversation.
- **If even first contact must be confidential,** email (above), or use the private report
  form on this repository's Security tab
  (https://github.com/Anyway-Audio/anyway-stream/security/advisories/new), with
  a title starting "Commercial Licensing (not a vulnerability)". It reaches
  only the maintainer, who closes it once a private channel is agreed.
