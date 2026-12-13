//! A tiny hand-written wiki database for unit tests, built in memory from `schema::SQL`.

use rusqlite::{Connection, params};
use wikihelp_core::normalize_name;
use wikihelp_core::schema::{SCHEMA_VERSION, SOURCE_TERRARIA, SQL};

/// (title, [(heading, text)]); the first section is the lead and has an empty heading.
const PAGES: &[(&str, &[(&str, &str)])] = &[
    (
        "Terra Blade",
        &[
            (
                "",
                "The Terra Blade is a Hardmode sword that fires a green projectile. It is crafted from a True Night's Edge and a Broken Hero Sword.",
            ),
            (
                "Crafting",
                "Crafted at a Mythril Anvil or Orichalcum Anvil.",
            ),
            ("Trivia", "The Terra Blade is used to craft the Zenith."),
        ],
    ),
    (
        "Hermes Boots",
        &[
            (
                "",
                "Hermes Boots are an accessory that lets the player run very fast.",
            ),
            (
                "Obtaining",
                "Hermes Boots are found in Wooden Chests and Gold Chests underground.",
            ),
            (
                "Notes",
                "They can be combined with other boots at a Tinkerer's Workshop.",
            ),
        ],
    ),
    (
        "Eye of Cthulhu",
        &[
            (
                "",
                "The Eye of Cthulhu is a pre-Hardmode boss. It is summoned with a Suspicious Looking Eye at night.",
            ),
            (
                "Tips",
                "Fight it in an arena of long platforms and keep moving sideways.",
            ),
            ("Drops", "It drops Demonite Ore or Crimtane Ore."),
            (
                "History",
                "Desktop 1.4.0.1: The Eye of Cthulhu can now be summoned by a Suspicious Looking Eye in the morning.",
            ),
        ],
    ),
    (
        "Skeletron",
        &[
            (
                "",
                "Skeletron is a pre-Hardmode boss that guards the Dungeon. Talk to the Old Man at night to summon it.",
            ),
            ("Tips", "Destroy the hands first, then attack the head."),
        ],
    ),
    (
        "Guide:Walkthrough",
        &[
            (
                "",
                "This guide walks through a typical game from a new world to the end.",
            ),
            (
                "Getting started",
                "Build a house, make a pickaxe and explore the surface.",
            ),
            (
                "Skeletron",
                "After Skeletron is defeated, the Dungeon opens. Skeletron must be beaten before entering it.",
            ),
            (
                "Wall of Flesh",
                "Go to the Underworld and summon the Wall of Flesh. Defeating it starts Hardmode.",
            ),
            (
                "Early Hardmode",
                "Break altars with a hammer and mine the new ores.",
            ),
        ],
    ),
    (
        "Guide:Walkthrough/Hardmode",
        &[
            ("", "This part of the walkthrough covers Hardmode."),
            (
                "Starting out",
                "Smash altars to spread new ores, then craft a better pickaxe.",
            ),
            (
                "Mechanical bosses",
                "Defeat the mechanical bosses to unlock Plantera.",
            ),
        ],
    ),
    (
        "Guide:Skeletron strategies",
        &[
            ("", "This guide describes ways to defeat Skeletron."),
            (
                "Arena",
                "Build a long platform arena in front of the Dungeon.",
            ),
            (
                "Weapons",
                "Use piercing weapons that hit the head and the hands.",
            ),
        ],
    ),
    (
        "Hardmode",
        &[(
            "",
            "Hardmode is the second part of a world, started by defeating the Wall of Flesh.",
        )],
    ),
    (
        "The Dungeon",
        &[(
            "",
            "The Dungeon is a large brick structure next to the ocean.",
        )],
    ),
    (
        "Hardmode Anvils",
        &[(
            "",
            "The Mythril Anvil and Orichalcum Anvil are Hardmode crafting stations.",
        )],
    ),
    (
        "Torches",
        &[("", "Torches are the most basic light source.")],
    ),
    (
        "Broken Hero Sword",
        &[(
            "",
            "The Broken Hero Sword is a crafting material dropped by Mothron.",
        )],
    ),
    (
        "True Night's Edge",
        &[(
            "",
            "True Night's Edge is a Hardmode sword made from a Night's Edge.",
        )],
    ),
    (
        "Guide (NPC)",
        &[("", "The Guide is the first NPC in a new world.")],
    ),
    (
        "Wire",
        &[(
            "",
            "Wire carries signals between mechanisms. Sold by the Mechanic.",
        )],
    ),
    (
        "Value",
        &[(
            "",
            "Value is what an item sells for. Items sell for a fifth of their buy price.",
        )],
    ),
    (
        "Summon weapons",
        &[(
            "",
            "Summon weapons summon minions that fight for the player.",
        )],
    ),
    (
        "Merchant",
        &[
            (
                "",
                "The Merchant is an NPC who moves in once the player has 50 silver.",
            ),
            (
                "Items sold",
                "Torches, Rope, Lesser Healing Potion, Mining Helmet.",
            ),
            (
                "Quotes",
                "Sell, sell, sell! I will sell you anything. Selling is my life, so buy what I sell.",
            ),
        ],
    ),
    (
        "Chlorophyte",
        &[(
            "",
            "Chlorophyte may refer to:\n- Chlorophyte Bar, a refined crafting material\n- Chlorophyte Ore, a natural raw material",
        )],
    ),
    (
        "Chlorophyte Ore",
        &[(
            "",
            "Chlorophyte Ore is found in the Underground Jungle in Hardmode.",
        )],
    ),
    (
        "Chlorophyte Bar",
        &[("", "Chlorophyte Bars are smelted from Chlorophyte Ore.")],
    ),
    (
        "Guide:Arena",
        &[
            ("", "An arena is an area built to fight a boss more easily."),
            (
                "Platforms",
                "Rows of wood platforms let the player move up and down.",
            ),
        ],
    ),
    (
        "Armor",
        &[
            ("", "Armor is a type of equipment worn in three slots."),
            (
                "Sets",
                "Armor sets give a set bonus when all pieces are worn.",
            ),
            ("Vanity", "Vanity armor changes looks only."),
        ],
    ),
    (
        "Brain of Cthulhu",
        &[
            (
                "",
                "Brain of Cthulhu\nStatistics\nType: Boss\nEnvironment: The Crimson\nThe Brain of Cthulhu is a pre-Hardmode boss.",
            ),
            (
                "Tips",
                "Armor with high defense helps against the Creepers.",
            ),
        ],
    ),
    (
        "Queen",
        &[(
            "",
            "Queen may refer to:\n- Queen Bee, a boss in the Underground Jungle\n- Queen Spider Staff, a summon weapon",
        )],
    ),
    (
        "Queen Bee",
        &[(
            "",
            "Queen Bee\nStatistics\nType: Boss\nThe Queen Bee is fought in the Jungle.",
        )],
    ),
    (
        "Queen Spider Staff",
        &[("", "The Queen Spider Staff summons a spider queen.")],
    ),
];

/// (alias, page title)
const ALIASES: &[(&str, &str)] = &[
    ("EoC", "Eye of Cthulhu"),
    ("Guide", "Guide (NPC)"),
    ("Torch", "Torches"),
    ("Mythril Anvil", "Hardmode Anvils"),
    ("Sell", "Value"),
    ("Summon", "Summon weapons"),
];

/// (term, kind) rows of the vocabulary table.
const VOCABULARY: &[(&str, &str)] = &[
    ("Armor", "item"),
    ("Brain of Cthulhu", "boss"),
    ("Eye of Cthulhu", "boss"),
    ("Skeletron", "boss"),
    ("The Dungeon", "biome"),
    ("Hardmode", "other"),
];

/// (result, amount, station, [(ingredient, amount)])
#[allow(clippy::type_complexity)]
const RECIPES: &[(&str, u32, &str, &[(&str, u32)])] = &[
    (
        "Terra Blade",
        1,
        "Mythril Anvil or Orichalcum Anvil",
        &[("True Night's Edge", 1), ("Broken Hero Sword", 1)],
    ),
    ("Torch", 3, "By Hand", &[("Gel", 1), ("Wood", 1)]),
    (
        "Hardmode Anvils",
        1,
        "Iron Anvil or Lead Anvil",
        &[("Mythril Bar", 10)],
    ),
];

pub(crate) fn build() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(SQL).unwrap();
    db.execute(
        "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
        params![SCHEMA_VERSION.to_string()],
    )
    .unwrap();
    for (i, (title, sections)) in PAGES.iter().enumerate() {
        let id = i as i64 + 1;
        db.execute(
            "INSERT INTO pages (id, source, path, title, title_norm) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id,
                SOURCE_TERRARIA,
                title.replace(' ', "_"),
                title,
                normalize_name(title)
            ],
        )
        .unwrap();
        for (ord, (heading, text)) in sections.iter().enumerate() {
            db.execute(
                "INSERT INTO sections (page_id, ord, title, heading, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, ord as i64, title, heading, text],
            )
            .unwrap();
        }
    }
    db.execute(
        "INSERT INTO sections_fts (sections_fts) VALUES ('rebuild')",
        [],
    )
    .unwrap();
    for (term, kind) in VOCABULARY {
        db.execute(
            "INSERT INTO vocabulary (term, kind) VALUES (?1, ?2)",
            params![term, kind],
        )
        .unwrap();
    }
    for (alias, title) in ALIASES {
        db.execute(
            "INSERT INTO aliases (alias, alias_norm, page_id)
             SELECT ?1, ?2, id FROM pages WHERE title = ?3",
            params![alias, normalize_name(alias), title],
        )
        .unwrap();
    }
    for (i, (result, amount, station, ingredients)) in RECIPES.iter().enumerate() {
        let id = i as i64 + 1;
        db.execute(
            "INSERT INTO recipes (id, source, result, result_norm, result_amount, station)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                SOURCE_TERRARIA,
                result,
                normalize_name(result),
                amount,
                station
            ],
        )
        .unwrap();
        for (ord, (name, n)) in ingredients.iter().enumerate() {
            db.execute(
                "INSERT INTO recipe_ingredients (recipe_id, ord, name, name_norm, amount)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, ord as i64, name, normalize_name(name), n],
            )
            .unwrap();
        }
    }
    db
}
