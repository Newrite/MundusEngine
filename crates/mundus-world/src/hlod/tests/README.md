# Forest packet integration tests

- [node_packet_tiers.rs](node_packet_tiers.rs) checks reuse of the same exact pose rows and publication of one consistent tier cut.
- [node_packet_coastal.rs](node_packet_coastal.rs) checks packed Coastal memberships and a modded layer pair. Its ignored cases require the pinned packs listed in `MUNDUS_COASTAL_INPUTS`. [Fixture setup](node_packet_coastal.rs)
