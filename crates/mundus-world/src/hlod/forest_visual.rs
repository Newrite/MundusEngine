//! Compact regional forest geometry for the primary visual view.

pub mod geometry;

pub const CATALOGUE_KEY: &str = "forest-visual/v1/catalogue.json";

/// Packed location of the visual forest mesh identified by its recipe and source.
pub fn product_key(product: [u8; 32]) -> String {
    format!(
        "forest-visual/v1/{}.mesh",
        blake3::Hash::from_bytes(product).to_hex()
    )
}

#[cfg(test)]
mod tests {
    use super::product_key;

    #[test]
    fn product_key_preserves_the_packed_visual_namespace_and_digest_encoding() {
        assert_eq!(
            product_key([0xab; 32]),
            "forest-visual/v1/abababababababababababababababababababababababababababababababab.mesh"
        );
    }
}
