//! Version-controlled commit pins for decomp fixture repositories.
//!
//! Bumping a pin is a conscious, version-controlled action.
//! Local drift does not accumulate.

pub struct DecompPin {
    pub name: &'static str,
    pub repo_url: &'static str,
    pub commit: &'static str,
    /// Commands run in the checkout to build what rotom reads from the decomp.
    pub build: &'static [&'static [&'static str]],
}

pub const POKEPLATINUM_PIN: DecompPin = DecompPin {
    name: "pokeplatinum",
    repo_url: "https://github.com/pret/pokeplatinum.git",
    commit: "27d419a6588771fdef357c8129840139e7d052ab",
    build: &[
        &["make", "build/build.ninja"],
        &["ninja", "-C", "build", "res/field/maps/mapbuild.stamp"],
    ],
};

pub const POKEHEARTGOLD_PIN: DecompPin = DecompPin {
    name: "pokeheartgold",
    repo_url: "https://github.com/pret/pokeheartgold.git",
    commit: "8b64f1e27998b3fd16611f1b8a2c31e0fc5796fa",
    build: &[
        &["make", "build/heartgold.us/build.ninja"],
        &[
            "ninja",
            "-C",
            "build/heartgold.us",
            "files/msgdata/msg.naix",
            "files/fielddata/eventdata/zone_event.naix",
            "files/fielddata/mapmatrix/map_matrix.naix",
        ],
    ],
};

pub const POKEDIAMOND_PIN: DecompPin = DecompPin {
    name: "pokediamond",
    repo_url: "https://github.com/pret/pokediamond.git",
    commit: "b623abef1b4dfe204ca50aab42447ac00c134290",
    build: &[],
};

pub const ALL_PINS: &[DecompPin] = &[POKEPLATINUM_PIN, POKEHEARTGOLD_PIN, POKEDIAMOND_PIN];
