# Direct-sun ray query checks

[direct_sun.rs](../direct_sun.rs) shares GI acceleration structures and hit metadata for an explicitly admitted opaque caster domain.

- [proof.rs](proof.rs) runs the packed-room proof using real main-eye depth and linear HDR.
- [cost.rs](cost.rs) records cost observations attached after the actual queue submission.
