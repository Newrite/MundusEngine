# Skin wire decoding

[decode.rs](decode.rs) implements bounded Serde decoding for rigs and playback. Read bounds come from the mesh descriptor. [skin.rs](../skin.rs) owns the rig, pose validation, normalized vertex influences, and conservative animated palette bounds. An authored rig's joints are parent-before-child and tracks loop with matching endpoint orientations.
