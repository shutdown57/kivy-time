//! Routing keys to shards. Part of the on-disk format: never change it.

/// The bytes that pick the shard: the Redis Cluster hash-tag rule. If the key
/// has a `{` with a later `}` and something between them, only that part is
/// hashed, so `user:{42}:a` and `user:{42}:b` share a shard.
#[must_use]
pub fn hash_input(key: &str) -> &str {
    if let Some(open) = key.find('{')
        && let Some(len) = key[open + 1..].find('}')
        && len > 0
    {
        return &key[open + 1..open + 1 + len];
    }
    key
}

/// `xxh3_64(hash_input(key), seed 0) % shards`.
#[must_use]
pub fn shard_for(key: &str, shards: u16) -> usize {
    #[allow(clippy::cast_possible_truncation)] // < shards, a u16
    let s = (xxhash_rust::xxh3::xxh3_64(hash_input(key).as_bytes()) % u64::from(shards)) as usize;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_tags_follow_redis() {
        // Examples from the Redis Cluster spec.
        assert_eq!(hash_input("{user1000}.following"), "user1000");
        assert_eq!(hash_input("foo{}{bar}"), "foo{}{bar}");
        assert_eq!(hash_input("foo{{bar}}zap"), "{bar");
        assert_eq!(hash_input("foo{bar}{zap}"), "bar");
        assert_eq!(hash_input("plain"), "plain");
        assert_eq!(hash_input("open{only"), "open{only");
    }

    #[test]
    fn routing_is_frozen() {
        // Changing these breaks every existing data directory.
        assert_eq!(xxhash_rust::xxh3::xxh3_64(b"hello"), 0x9555_e855_5c62_dcfd);
        assert_eq!(shard_for("a{x}", 16), shard_for("b{x}", 16));
    }
}
