//! HTML cleaning and recipe extraction on hand-written excerpts of wiki markup
//! (`tests/fixtures/*.html`).

use wiki::{Page, parse_page, recipe_line, vocabulary_kind};
use wikihelp_core::{Ingredient, Recipe};

fn fixture(name: &str) -> Page {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let html = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    parse_page(&html)
}

fn all_text(page: &Page) -> String {
    page.sections
        .iter()
        .map(|s| format!("## {}\n{}", s.heading, s.text))
        .collect::<Vec<_>>()
        .join("\n")
}

fn ing(name: &str, amount: u32) -> Ingredient {
    Ingredient {
        name: name.into(),
        amount,
    }
}

#[test]
fn splits_page_into_sections_by_heading() {
    let page = fixture("page.html");
    let headings: Vec<(u32, &str)> = page
        .sections
        .iter()
        .map(|s| (s.ord, s.heading.as_str()))
        .collect();
    // "Crafting" has no text of its own, "Crafting tree", "Empty heading" and "References"
    // have nothing left after cleaning.
    assert_eq!(
        headings,
        [
            (0, ""),
            (1, "Crafting > Recipes"),
            (2, "Notes"),
            (3, "Trivia")
        ]
    );
}

#[test]
fn lead_has_infobox_stats_and_intro() {
    let page = fixture("page.html");
    assert_eq!(
        page.sections[0].text,
        "Test Sword (Second Form)\n\
         Statistics\n\
         Type: Weapon, Crafting material\n\
         Damage: 50 (Melee)\n\
         Sell: 7 Gold 50 Silver\n\
         Rarity: Pink (Rarity level: 5)\n\
         Contact: 32/70 (contact) / 68 (Skull) / 91 (Skull)\n\
         Max Life: 100 / 200 / 300\n\
         Drops\n\
         Coins: 12 Silver / 30 Silver\n\
         Item (Quantity): Rate\n\
         Lens (only at night) (1–2): 50%\n\
         Inflicts debuff\n\
         The Test Sword is a Hardmode sword."
    );
}

#[test]
fn renders_recipes_lists_and_tables() {
    let page = fixture("page.html");
    assert_eq!(
        page.sections[1].text,
        "Test Sword: Iron Bar (5) @ Mythril Anvil or Orichalcum Anvil"
    );
    assert_eq!(
        page.sections[2].text,
        "- First note about the Iron Bar recipe.\n  - A nested note.\n- Second note.\n\
         - It spawns with a roar.\n\
         - Eating it gives Well Fed 4 minutes.\n\
         - The Princess Fish (25 Silver) sells well.\n\
         - The Guide sells it for Pumpkin (15)."
    );
    assert_eq!(
        page.sections[3].text,
        // Hidden sort keys (<s><span class="eil">) do not repeat the entity names.
        "Swing colors\nSword | Color\nCopper Shortsword | Light orange\n\
         Teacup | Crafting ( @ Teapot ): Bottled Water, Tea Leaves (2)\n\
         Set | Books, Shelves\n\
         Sold | Lesser Healing Potion, Healing Potion (HM)\n\
         Entity | Rate\nGold Chest | 1%\nBlue Jellyfish | 2%\n\
         It keeps these functions:"
    );
}

#[test]
fn drops_chrome_scripts_images_and_navboxes() {
    let page = fixture("page.html");
    let text = all_text(&page);
    for gone in [
        "script text",
        "leaked",
        "color: red",
        "main page whose information",
        "item sprite",
        "thumbnail caption",
        "[edit]",
        "[1]",
        "A footnote",
        "Iron Bar × 5",
        "Desktop version",
        "Navbox Sword",
        "Melee Weapons",
        "Hidden text",
        "issued from Terraria Wiki",
        "Categories",
        "Use",
        "info request",
        "list of requests",
        "transcluded from",
        "requires JavaScript",
        "Click/tap here",
    ] {
        assert!(!text.contains(gone), "{gone:?} should be dropped:\n{text}");
    }
}

#[test]
fn reads_visible_categories() {
    let page = fixture("page.html");
    assert_eq!(page.categories, ["Weapon items", "Craftable items"]);
    assert_eq!(vocabulary_kind(&page.categories), Some("item"));
    assert_eq!(page.soft_redirect, None);
}

#[test]
fn extracts_page_recipe() {
    let page = fixture("page.html");
    assert_eq!(
        page.recipes,
        [Recipe {
            result: "Test Sword".into(),
            result_amount: 1,
            ingredients: vec![ing("Iron Bar", 5)],
            station: "Mythril Anvil or Orichalcum Anvil".into(),
        }]
    );
}

#[test]
fn soft_redirect_stub() {
    let page = fixture("soft_redirect.html");
    assert_eq!(page.soft_redirect.as_deref(), Some("Torches"));
    assert!(page.sections.is_empty());
    assert!(page.recipes.is_empty());

    let encoded = parse_page(
        r#"<html><head><meta http-equiv="Refresh" content="0;URL='./Night%27s_Edge'"></head></html>"#,
    );
    assert_eq!(encoded.soft_redirect.as_deref(), Some("Night's_Edge"));
}

#[test]
fn multi_recipe_item_with_rowspans() {
    let page = fixture("recipes.html");
    let nights_edge: Vec<&Recipe> = page
        .recipes
        .iter()
        .filter(|r| r.result == "Night's Edge")
        .collect();
    assert_eq!(nights_edge.len(), 2);
    assert_eq!(
        nights_edge[0].ingredients,
        [ing("Light's Bane", 1), ing("Muramasa", 1)]
    );
    // Second row: result and station carried down by rowspan; version icon left out.
    assert_eq!(
        nights_edge[1].ingredients,
        [ing("Blood Butcherer", 1), ing("Muramasa", 1)]
    );
    for r in nights_edge {
        assert_eq!(r.station, "Demon Altar or Crimson Altar");
    }
}

#[test]
fn amounts_versions_and_placeholders() {
    let page = fixture("recipes.html");
    let arrows: Vec<&Recipe> = page
        .recipes
        .iter()
        .filter(|r| r.result == "Wooden Arrow")
        .collect();
    // The old-gen console / 3DS row is skipped; the Desktop one is kept.
    assert_eq!(arrows.len(), 1);
    assert_eq!(arrows[0].result_amount, 25);
    assert_eq!(
        arrows[0].ingredients,
        [ing("Any Wood", 1), ing("Stone Block", 1)]
    );
    assert_eq!(arrows[0].station, "Work Bench");

    // Hidden internal IDs are not part of names; "1,000" is an amount.
    let hellfire = page
        .recipes
        .iter()
        .find(|r| r.result == "Hellfire Arrow")
        .unwrap();
    assert_eq!(hellfire.result_amount, 1000);
    assert_eq!(
        hellfire.ingredients,
        [ing("Wooden Arrow", 1000), ing("Hellstone Bar", 1)]
    );
    assert_eq!(hellfire.station, "By Hand");

    assert!(
        page.skipped_recipes
            .contains(&"not on Desktop: Wooden Arrow".to_string())
    );
    assert!(
        page.skipped_recipes
            .contains(&"not craftable: Obsidian Chair".to_string())
    );
    // Rows that only say how the item is obtained: prose instead of ingredients, or "n/a" as
    // the station.
    for name in ["Hallowed Bar", "Ectoplasm"] {
        assert!(!page.recipes.iter().any(|r| r.result == name), "{name}");
        assert!(
            page.skipped_recipes
                .contains(&format!("not craftable: {name}")),
            "{name}"
        );
    }
}

#[test]
fn station_from_caption() {
    let page = fixture("recipes.html");
    let pick = page
        .recipes
        .iter()
        .find(|r| r.result == "Molten Pickaxe")
        .unwrap();
    // Caption spelling "Iron or Lead Anvil" is stored as on item pages.
    assert_eq!(pick.station, "Iron Anvil or Lead Anvil");
    assert_eq!(pick.ingredients, [ing("Hellstone Bar", 20)]);

    let shimmer = page
        .recipes
        .iter()
        .find(|r| r.result == "True Copper Shortsword")
        .unwrap();
    assert_eq!(shimmer.station, "Shimmer");
    assert_eq!(shimmer.ingredients, [ing("Zenith", 1)]);
}

#[test]
fn list_tables_without_a_station() {
    let page = fixture("recipes.html");
    // No station column and no caption: the station is unknown, so no recipe...
    assert!(!page.recipes.iter().any(|r| r.result == "Archery Potion"));
    assert!(
        page.skipped_recipes
            .contains(&"station unknown: Archery Potion".to_string())
    );
    // ...but the table's other columns stay in the text.
    let list = page
        .sections
        .iter()
        .find(|s| s.heading == "Potion list")
        .unwrap();
    assert_eq!(
        list.text,
        "Potion | Ingredients | Duration\nArchery Potion | Bottled Water, Daybloom | 4 minutes"
    );
}

#[test]
fn ignores_recipe_tables_in_navboxes() {
    let page = fixture("recipes.html");
    assert!(!page.recipes.iter().any(|r| r.result == "Navbox Thing"));
    assert_eq!(page.recipes.len(), 6);
}

#[test]
fn recipe_sections_use_recipe_lines() {
    let page = fixture("recipes.html");
    let multi = &page.sections[0];
    assert_eq!(multi.heading, "Two recipes, shared station");
    let expected: Vec<String> = page.recipes[..2].iter().map(recipe_line).collect();
    assert_eq!(multi.text, expected.join("\n"));
    assert_eq!(
        multi.text,
        "Night's Edge: Light's Bane (1), Muramasa (1) @ Demon Altar or Crimson Altar\n\
         Night's Edge: Blood Butcherer (1), Muramasa (1) @ Demon Altar or Crimson Altar"
    );
}
