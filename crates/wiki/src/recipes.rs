//! Recipe extraction from the wiki's `table.recipes` tables.
//!
//! Table shape (wiki.gg Terraria `{{recipes}}` template):
//! - Header cells `th.result`, `th.ingredients` and usually `th.station`. Station pages
//!   (e.g. Hardmode Anvils) leave out the station column and name the station in the
//!   `<caption>`; Shimmer tables do the same with the caption "Shimmer". A few list pages
//!   (e.g. Buff potions) reuse the class with neither; their recipes are skipped, since the
//!   station is unknown (the items' own pages have them).
//! - One `tr` per recipe. `td.result` spans several rows when an item has several recipes;
//!   `td.station` spans the rows that share a station.
//! - Amounts are `span.am` after the item name; a missing amount means 1.
//! - `div.version-note` ("[Desktop] [Console] only:") or a version icon (`span.eico`) on the
//!   result limits the recipe to some game versions. Recipes not available on Desktop are
//!   skipped, since the app targets PC.
//! - Rows with an empty ingredients cell (`data-topextrow-id`) list set items that cannot be
//!   crafted; they are skipped.

use ego_tree::NodeRef;
use scraper::{ElementRef, Node};
use wikihelp_core::{Ingredient, Recipe};

use crate::text::{has_class, inline_text, is_dropped};

/// Station text the wiki uses for recipes that need no station.
pub const BY_HAND: &str = "By Hand";

/// Header cell classes of a standard recipes table.
const STANDARD_COLUMNS: &[&str] = &["result", "ingredients", "station"];

/// Station spellings that differ between item pages and station-page captions or older
/// tables, mapped to the item-page spelling so the same recipe is stored once. Each applies to
/// a whole requirement, i.e. one part of a station split on " and ".
const STATION_SPELLINGS: &[(&str, &str)] = &[
    ("Iron or Lead Anvil", "Iron Anvil or Lead Anvil"),
    ("Shimmer Transmutation", "Shimmer"),
    (
        "Chlorophyte Extractinator Conversion",
        "Chlorophyte Extractinator",
    ),
    ("Water or Sink", "Water or Sink or Water fountain"),
];

/// Recipes from one table, plus rows that were left out and why.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TableRecipes {
    pub recipes: Vec<Recipe>,
    /// One entry per skipped row: "reason: result name".
    pub skipped: Vec<String>,
    /// `true` when every column is a recipe column (result, ingredients, station), so the
    /// recipes say everything the table does. Other tables carry extra columns (tooltip,
    /// duration...) and should also be rendered as plain tables.
    pub standard: bool,
}

/// A recipe as one line of text, e.g.
/// `Terra Blade: True Night's Edge (1), Broken Hero Sword (1) @ Mythril Anvil or Orichalcum Anvil`.
/// The result amount is shown only when it is more than 1: `Wooden Arrow (25): ...`.
pub fn recipe_line(r: &Recipe) -> String {
    let mut s = r.result.clone();
    if r.result_amount != 1 {
        s.push_str(&format!(" ({})", r.result_amount));
    }
    s.push_str(": ");
    let ings: Vec<String> = r
        .ingredients
        .iter()
        .map(|i| format!("{} ({})", i.name, i.amount))
        .collect();
    s.push_str(&ings.join(", "));
    s.push_str(" @ ");
    s.push_str(&r.station);
    s
}

/// The item-page spelling of a station, e.g. "Iron or Lead Anvil and Ecto Mist" ->
/// "Iron Anvil or Lead Anvil and Ecto Mist".
pub fn canonical_station(station: &str) -> String {
    station
        .split(" and ")
        .map(|part| {
            STATION_SPELLINGS
                .iter()
                .find(|(from, _)| *from == part)
                .map_or(part, |(_, to)| *to)
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

/// Station cell text meaning "no station": the row is not a crafting recipe (e.g. "Hallowed
/// Bar <- Dropped by the mechanical bosses @ n/a" on the Bars page).
fn is_no_station(station: &str) -> bool {
    matches!(
        station.trim().to_ascii_lowercase().as_str(),
        "n/a" | "na" | "none" | "-" | "—"
    )
}

fn element_children<'a>(node: NodeRef<'a, Node>) -> impl Iterator<Item = ElementRef<'a>> {
    node.children().filter_map(ElementRef::wrap)
}

/// Rows of a table, not descending into nested tables.
fn table_rows(table: ElementRef<'_>) -> Vec<ElementRef<'_>> {
    let mut rows = Vec::new();
    for child in element_children(*table) {
        match child.value().name() {
            "tr" => rows.push(child),
            "thead" | "tbody" | "tfoot" => {
                rows.extend(element_children(*child).filter(|e| e.value().name() == "tr"))
            }
            _ => {}
        }
    }
    rows
}

fn find_descendant<'a>(node: ElementRef<'a>, class: &str) -> Option<ElementRef<'a>> {
    node.descendants()
        .filter_map(ElementRef::wrap)
        .find(|e| has_class(e.value(), class))
}

/// Parses an amount such as "20", "1,000" or "5 (Expert)". Missing or unreadable means 1.
fn parse_amount(cell: ElementRef<'_>) -> u32 {
    let Some(am) = find_descendant(cell, "am") else {
        return 1;
    };
    let text = inline_text(*am, &[]);
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse().ok().filter(|&n| n > 0).unwrap_or(1)
}

/// Item name of a result cell or ingredient item: the text without the amount, version icons,
/// notes and the hidden internal ID.
fn item_name(node: ElementRef<'_>) -> String {
    inline_text(*node, &["am", "note-text", "id"])
}

/// Whether a result cell's version markers include Desktop. No markers means all versions.
fn available_on_desktop(cell: ElementRef<'_>) -> bool {
    let mut marked = false;
    for e in cell.descendants().filter_map(ElementRef::wrap) {
        let el = e.value();
        if has_class(el, "version-note") {
            marked = true;
            let titles = e
                .descendants()
                .filter_map(ElementRef::wrap)
                .filter_map(|a| a.value().attr("title"));
            let text = inline_text(*e, &[]);
            if titles
                .chain(std::iter::once(text.as_str()))
                .any(|t| t.contains("Desktop"))
            {
                return true;
            }
        } else if has_class(el, "eico") {
            marked = true;
            if el.attr("title").is_some_and(|t| t.contains("Desktop")) {
                return true;
            }
        }
    }
    !marked
}

#[derive(Clone)]
struct Carried<T> {
    value: T,
    rows_left: u32,
}

fn rowspan(cell: ElementRef<'_>) -> u32 {
    cell.value()
        .attr("rowspan")
        .and_then(|r| r.trim().parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1)
}

/// Takes the cell value from this row, or the value carried down by an earlier `rowspan`.
fn take_or_carry<T: Clone>(
    cell: Option<ElementRef<'_>>,
    carried: &mut Option<Carried<T>>,
    parse: impl FnOnce(ElementRef<'_>) -> T,
) -> Option<T> {
    match cell {
        Some(c) => {
            let value = parse(c);
            let span = rowspan(c);
            *carried = (span > 1).then(|| Carried {
                value: value.clone(),
                rows_left: span - 1,
            });
            Some(value)
        }
        None => match carried {
            Some(c) if c.rows_left > 0 => {
                c.rows_left -= 1;
                Some(c.value.clone())
            }
            _ => None,
        },
    }
}

#[derive(Clone)]
struct ResultCell {
    name: String,
    amount: u32,
    desktop: bool,
}

fn ingredients_of(cell: ElementRef<'_>) -> Vec<Ingredient> {
    let items: Vec<ElementRef<'_>> = cell
        .descendants()
        .filter_map(ElementRef::wrap)
        .filter(|e| e.value().name() == "li" && !is_dropped(e.value()))
        .collect();
    if items.is_empty() {
        // No list: one ingredient, if the cell holds an item entry (`span.i`). Plain prose
        // such as "Dropped by the mechanical bosses" is not an ingredient.
        if find_descendant(cell, "i").is_none() {
            return Vec::new();
        }
        let name = item_name(cell);
        if name.is_empty() {
            return Vec::new();
        }
        return vec![Ingredient {
            name,
            amount: parse_amount(cell),
        }];
    }
    items
        .into_iter()
        .map(|li| Ingredient {
            name: item_name(li),
            amount: parse_amount(li),
        })
        .filter(|i| !i.name.is_empty())
        .collect()
}

/// Extracts the recipes of one `table.recipes` element.
pub fn parse_recipe_table(table: ElementRef<'_>) -> TableRecipes {
    let mut out = TableRecipes::default();

    let caption = element_children(*table)
        .find(|e| e.value().name() == "caption")
        .map(|c| inline_text(*c, &[]))
        .filter(|c| !c.is_empty());

    let rows = table_rows(table);
    let header: Vec<ElementRef<'_>> = rows
        .iter()
        .flat_map(|r| element_children(**r))
        .filter(|c| c.value().name() == "th")
        .collect();
    out.standard = !header.is_empty()
        && header
            .iter()
            .all(|th| STANDARD_COLUMNS.iter().any(|c| has_class(th.value(), c)));
    let has_station_column = header.iter().any(|th| has_class(th.value(), "station"))
        || rows.iter().any(|r| {
            element_children(**r)
                .any(|c| c.value().name() == "td" && has_class(c.value(), "station"))
        });
    // Without a station column the caption names the station; with neither it is unknown.
    let fixed_station = if has_station_column {
        None
    } else {
        Some(caption.clone())
    };

    let mut result: Option<Carried<ResultCell>> = None;
    let mut station: Option<Carried<String>> = None;

    for row in rows {
        let cells: Vec<ElementRef<'_>> = element_children(*row)
            .filter(|c| c.value().name() == "td")
            .collect();
        if cells.is_empty() {
            continue; // header row
        }
        let cell = |class: &str| cells.iter().copied().find(|c| has_class(c.value(), class));

        let res = take_or_carry(cell("result"), &mut result, |c| ResultCell {
            name: item_name(c),
            amount: parse_amount(c),
            desktop: available_on_desktop(c),
        });
        let st = match &fixed_station {
            Some(caption) => caption.clone(),
            None => take_or_carry(cell("station"), &mut station, |c| inline_text(*c, &[])),
        };
        let Some(res) = res.filter(|r| !r.name.is_empty()) else {
            out.skipped.push("row without a result".into());
            continue;
        };
        let ingredients = cell("ingredients").map(ingredients_of).unwrap_or_default();
        if ingredients.is_empty() {
            // Placeholder rows for set items that cannot be crafted.
            out.skipped.push(format!("not craftable: {}", res.name));
            continue;
        }
        if !res.desktop {
            out.skipped.push(format!("not on Desktop: {}", res.name));
            continue;
        }
        let station = match st {
            Some(s) if is_no_station(&s) => {
                out.skipped.push(format!("not craftable: {}", res.name));
                continue;
            }
            Some(s) if !s.is_empty() => canonical_station(&s),
            _ => {
                out.skipped.push(format!("station unknown: {}", res.name));
                continue;
            }
        };

        out.recipes.push(Recipe {
            result: res.name,
            result_amount: res.amount,
            ingredients,
            station,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_format() {
        let r = Recipe {
            result: "Wooden Arrow".into(),
            result_amount: 25,
            ingredients: vec![
                Ingredient {
                    name: "Any Wood".into(),
                    amount: 1,
                },
                Ingredient {
                    name: "Stone Block".into(),
                    amount: 1,
                },
            ],
            station: "Work Bench".into(),
        };
        assert_eq!(
            recipe_line(&r),
            "Wooden Arrow (25): Any Wood (1), Stone Block (1) @ Work Bench"
        );
    }

    #[test]
    fn station_spellings() {
        assert_eq!(
            canonical_station("Iron or Lead Anvil"),
            "Iron Anvil or Lead Anvil"
        );
        assert_eq!(
            canonical_station("Iron or Lead Anvil and Ecto Mist"),
            "Iron Anvil or Lead Anvil and Ecto Mist"
        );
        assert_eq!(canonical_station("Shimmer Transmutation"), "Shimmer");
        assert_eq!(
            canonical_station("Work Bench and Water or Sink"),
            "Work Bench and Water or Sink or Water fountain"
        );
        assert_eq!(
            canonical_station("Work Bench and Water or Sink or Water fountain"),
            "Work Bench and Water or Sink or Water fountain"
        );
        assert_eq!(canonical_station("Work Bench"), "Work Bench");
    }
}
