// Offline Semantic "Vibe" Search Engine: natural-language query parser, 256-dim quantized
// (64-dim Cinema & Anime Semantic Ontology + 192-dim feature-hashed word/bigram/trigram)
// L2-normalized i8 vector engine, compact cache-friendly in-memory index, and dedicated
// SQLite WAL persistence (`data/vibe.db`) with `PRAGMA wal_checkpoint(TRUNCATE)`.

use crate::app::App;
use crate::catalog::Item;
use crate::meta::{genre_name, Meta};
use crate::re;
use crate::util::{norm, now_ms, tmdb_img};
use chrono::Datelike;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

const SCHEMA_VERSION: &str = "1";
const VEC_DIM: usize = 256;
const ONTOLOGY_DIM: usize = 64;
const SUBWORD_DIM: usize = VEC_DIM - ONTOLOGY_DIM; // 192

// Compact bitflags stored on every indexed item
const FLAG_4K: u32 = 1 << 0;
const FLAG_HDR: u32 = 1 << 1;
const FLAG_DOLBY: u32 = 1 << 2;
const FLAG_HAS_DUB: u32 = 1 << 3;
const FLAG_IS_ANIME: u32 = 1 << 4;
const FLAG_CAM_ONLY: u32 = 1 << 5;
const FLAG_HIGH_SUB: u32 = 1 << 6;
const FLAG_PRESTIGE: u32 = 1 << 7;

// Canonical genre bit positions for branch-free negation & matching
const GENRE_ACTION: u32 = 1 << 0;
const GENRE_ADVENTURE: u32 = 1 << 1;
const GENRE_ANIMATION: u32 = 1 << 2;
const GENRE_COMEDY: u32 = 1 << 3;
const GENRE_CRIME: u32 = 1 << 4;
const GENRE_DOCUMENTARY: u32 = 1 << 5;
const GENRE_DRAMA: u32 = 1 << 6;
const GENRE_FAMILY: u32 = 1 << 7;
const GENRE_FANTASY: u32 = 1 << 8;
const GENRE_HISTORY: u32 = 1 << 9;
const GENRE_HORROR: u32 = 1 << 10;
const GENRE_MUSIC: u32 = 1 << 11;
const GENRE_MYSTERY: u32 = 1 << 12;
const GENRE_ROMANCE: u32 = 1 << 13;
const GENRE_SCIFI: u32 = 1 << 14;
const GENRE_THRILLER: u32 = 1 << 15;
const GENRE_WAR: u32 = 1 << 16;
const GENRE_WESTERN: u32 = 1 << 17;
const GENRE_KIDS: u32 = 1 << 18;
const GENRE_REALITY: u32 = 1 << 19;

// ---------------------------------------------------------------------------
// 1. 64-Dimension Curated Cinema & Anime Semantic Ontology
// ---------------------------------------------------------------------------

struct ConceptDef {
    label: &'static str,
    terms: &'static [(&'static str, f32)],
    genre_bits: u32,
    tmdb_kw: &'static [i64],
}

const ONTOLOGY: [ConceptDef; ONTOLOGY_DIM] = [
    // 0: Neo-noir
    ConceptDef {
        label: "Neo-noir mood",
        terms: &[
            ("neo noir", 3.4), ("neo-noir", 3.4), ("noir", 2.8), ("hardboiled", 2.6),
            ("femme fatale", 2.6), ("private eye", 2.2), ("gumshoe", 2.2), ("cynical detective", 2.4),
            ("shadowy", 1.5), ("morally gray", 1.6), ("morally grey", 1.6), ("trench coat", 1.6),
            ("detective", 1.3), ("underworld", 1.4), ("corrupt city", 1.8), ("midnight", 1.0),
            ("blade runner", 2.0), ("chinatown", 1.6), ("sin city", 1.8), ("neon noir", 3.0),
        ],
        genre_bits: GENRE_CRIME | GENRE_MYSTERY,
        tmdb_kw: &[703, 10714, 156075],
    },
    // 1: Rainy & atmospheric
    ConceptDef {
        label: "Rainy & atmospheric",
        terms: &[
            ("rainy", 2.8), ("rain", 2.2), ("rain-slicked", 2.8), ("rain slicked", 2.8),
            ("rain-soaked", 2.8), ("rain soaked", 2.8), ("atmospheric", 2.6), ("atmosphere", 2.0),
            ("moody", 2.2), ("brooding", 2.0), ("misty", 1.8), ("foggy", 1.8), ("fog", 1.4),
            ("stormy", 1.6), ("storm", 1.1), ("nocturnal", 2.0), ("melancholic", 1.8),
            ("melancholy", 1.8), ("dreary", 1.6), ("overcast", 1.5), ("wet streets", 2.4),
            ("drizzle", 1.8), ("somber", 1.6), ("haunting", 1.5), ("twilight", 1.2),
        ],
        genre_bits: 0,
        tmdb_kw: &[316421],
    },
    // 2: Cyberpunk & sci-fi
    ConceptDef {
        label: "Cyberpunk & sci-fi",
        terms: &[
            ("cyberpunk", 3.4), ("replicant", 2.6), ("android", 2.2), ("cyborg", 2.2),
            ("dystopian", 2.0), ("dystopia", 2.0), ("futuristic", 1.9), ("sci-fi", 2.0),
            ("sci fi", 2.0), ("scifi", 2.0), ("science fiction", 2.0), ("megacorp", 2.4),
            ("virtual reality", 2.0), ("neural", 1.6), ("synthetic", 1.5), ("cybernetic", 2.4),
            ("artificial intelligence", 2.0), ("metropolis", 1.5), ("neon city", 2.2),
            ("neon", 1.4), ("high tech", 1.6), ("simulation", 1.6), ("hologram", 1.5),
        ],
        genre_bits: GENRE_SCIFI,
        tmdb_kw: &[12190, 4565, 310],
    },
    // 3: Space & cosmic epic
    ConceptDef {
        label: "Space & cosmic epic",
        terms: &[
            ("space opera", 3.0), ("interstellar", 2.6), ("spaceship", 2.2), ("starship", 2.2),
            ("galaxy", 2.0), ("galactic", 2.0), ("astronaut", 2.2), ("cosmos", 2.0),
            ("cosmic", 1.7), ("planet", 1.5), ("alien", 1.6), ("extraterrestrial", 1.8),
            ("wormhole", 2.2), ("space", 1.4), ("orbit", 1.4), ("mars", 1.5), ("colony", 1.3),
            ("universe", 1.2), ("nebula", 1.8), ("deep space", 2.4),
        ],
        genre_bits: GENRE_SCIFI,
        tmdb_kw: &[9882, 161176],
    },
    // 4: Mind-bending & cerebral
    ConceptDef {
        label: "Mind-bending & cerebral",
        terms: &[
            ("mind-bending", 3.4), ("mind bending", 3.4), ("mindbend", 3.0), ("mindfuck", 3.0),
            ("cerebral", 2.8), ("time loop", 2.6), ("time travel", 2.4), ("paradox", 2.4),
            ("multiverse", 2.2), ("parallel universe", 2.4), ("labyrinth", 1.8), ("puzzle box", 2.6),
            ("subconscious", 2.2), ("reality bending", 2.8), ("surreal", 2.2), ("trippy", 2.0),
            ("nonlinear", 2.2), ("non-linear", 2.2), ("dream", 1.3), ("dreams", 1.3),
            ("philosophical", 1.8), ("existential", 1.9), ("amnesia", 1.6), ("memory", 1.2),
            ("twist", 1.4), ("mind", 0.9), ("inception", 2.0), ("simulated reality", 2.4),
        ],
        genre_bits: GENRE_SCIFI | GENRE_MYSTERY,
        tmdb_kw: &[4379, 1566, 207268],
    },
    // 5: Unreliable narrator
    ConceptDef {
        label: "Unreliable narrator",
        terms: &[
            ("unreliable narrator", 3.6), ("unreliable", 2.2), ("hallucination", 2.4),
            ("hallucinations", 2.4), ("delusion", 2.2), ("delusional", 2.2),
            ("split personality", 2.4), ("fractured psyche", 2.6), ("gaslighting", 2.2),
            ("gaslight", 2.0), ("paranoia", 2.0), ("paranoid", 2.0), ("sanity", 1.8),
            ("madness", 1.6), ("illusion", 1.6), ("twist ending", 2.4), ("deception", 1.5),
            ("perception", 1.4), ("dissociative", 2.2), ("memory loss", 1.8),
        ],
        genre_bits: GENRE_THRILLER | GENRE_MYSTERY,
        tmdb_kw: &[10085, 1930],
    },
    // 6: Psychological thriller
    ConceptDef {
        label: "Psychological thriller",
        terms: &[
            ("psychological thriller", 3.4), ("psychological", 2.4), ("thriller", 2.0),
            ("suspense", 2.0), ("suspenseful", 2.0), ("tense", 1.9), ("tension", 1.7),
            ("cat and mouse", 2.4), ("cat-and-mouse", 2.4), ("obsession", 1.9), ("obsessive", 1.9),
            ("mind game", 2.4), ("mind games", 2.4), ("manipulation", 1.8), ("sinister", 1.8),
            ("dread", 2.0), ("gripping", 1.7), ("chilling", 1.8), ("stalker", 1.8),
            ("unsettling", 1.9), ("nerve-wracking", 2.0), ("paranoid thriller", 2.6),
        ],
        genre_bits: GENRE_THRILLER,
        tmdb_kw: &[12565, 10714],
    },
    // 7: Slow-burn tension
    ConceptDef {
        label: "Slow-burn tension",
        terms: &[
            ("slow-burn", 3.4), ("slow burn", 3.4), ("slowburn", 3.2), ("meditative", 2.4),
            ("deliberate", 2.0), ("simmering", 2.2), ("patient", 1.6), ("measured", 1.6),
            ("understated", 1.9), ("quiet intensity", 2.4), ("hypnotic", 2.0), ("lingering", 1.8),
            ("contemplative", 2.2), ("unhurried", 2.0), ("methodical", 1.9), ("austere", 1.8),
            ("atmospheric dread", 2.4), ("quiet", 1.1), ("subtle", 1.4),
        ],
        genre_bits: GENRE_DRAMA,
        tmdb_kw: &[],
    },
    // 8: High-octane action
    ConceptDef {
        label: "High-octane action",
        terms: &[
            ("adrenaline", 2.8), ("high-octane", 3.0), ("high octane", 3.0), ("action", 1.9),
            ("explosive", 2.0), ("relentless", 2.0), ("kinetic", 2.2), ("nonstop", 2.0),
            ("gunfight", 2.2), ("shootout", 2.2), ("car chase", 2.2), ("stunt", 1.6),
            ("brawl", 1.8), ("mercenary", 1.8), ("assassin", 2.0), ("hitman", 2.0),
            ("tactical", 1.7), ("raid", 1.5), ("combat", 1.6), ("visceral", 1.6),
            ("fighting", 1.4), ("fight", 1.2), ("action-packed", 2.4),
        ],
        genre_bits: GENRE_ACTION,
        tmdb_kw: &[782, 10051],
    },
    // 9: Heist & crime caper
    ConceptDef {
        label: "Heist & crime caper",
        terms: &[
            ("heist", 3.4), ("robbery", 2.4), ("bank job", 2.6), ("vault", 1.8),
            ("con artist", 2.4), ("con man", 2.4), ("caper", 2.6), ("scam", 1.8),
            ("syndicate", 2.0), ("cartel", 2.0), ("mafia", 2.2), ("mob", 1.8),
            ("gangster", 2.2), ("organized crime", 2.4), ("kingpin", 2.0), ("smuggling", 1.8),
            ("mastermind", 1.8), ("getaway", 1.8), ("crime lord", 2.0), ("crime", 1.3),
            ("thief", 1.8), ("thieves", 1.8), ("crew", 1.1),
        ],
        genre_bits: GENRE_CRIME,
        tmdb_kw: &[10051, 642, 10391],
    },
    // 10: Mystery & whodunit
    ConceptDef {
        label: "Mystery & whodunit",
        terms: &[
            ("whodunit", 3.4), ("murder mystery", 3.0), ("mystery", 2.2), ("investigation", 2.0),
            ("investigator", 2.0), ("clues", 2.0), ("clue", 1.8), ("suspect", 1.9),
            ("suspects", 1.9), ("cold case", 2.4), ("forensic", 1.8), ("sleuth", 2.4),
            ("missing person", 1.8), ("disappearance", 1.8), ("disappears", 1.6),
            ("deduction", 2.2), ("uncover", 1.5), ("secret", 1.1), ("conspiracy", 1.6),
            ("enigma", 1.8), ("riddle", 1.6),
        ],
        genre_bits: GENRE_MYSTERY,
        tmdb_kw: &[10714, 703],
    },
    // 11: Revenge & vendetta
    ConceptDef {
        label: "Revenge & vendetta",
        terms: &[
            ("revenge", 3.2), ("vengeance", 3.0), ("vendetta", 3.0), ("payback", 2.4),
            ("retribution", 2.4), ("avenge", 2.6), ("vigilante", 2.2), ("reckoning", 2.0),
            ("blood oath", 2.2), ("betrayed", 1.8), ("betrayal", 1.7), ("ruthless", 1.5),
            ("hunted", 1.6), ("repay", 1.4), ("avenging", 2.6),
        ],
        genre_bits: GENRE_ACTION | GENRE_THRILLER,
        tmdb_kw: &[9748],
    },
    // 12: Survival & high stakes
    ConceptDef {
        label: "Survival & high stakes",
        terms: &[
            ("survival", 3.0), ("survive", 2.4), ("stranded", 2.4), ("shipwreck", 2.2),
            ("disaster", 2.0), ("wilderness", 1.8), ("expedition", 1.6), ("trapped", 2.0),
            ("siege", 1.8), ("last stand", 2.2), ("rescue", 1.5), ("starving", 1.6),
            ("bunker", 1.7), ("high stakes", 1.8), ("life or death", 2.2), ("fight to survive", 2.6),
        ],
        genre_bits: GENRE_THRILLER | GENRE_ADVENTURE,
        tmdb_kw: &[10349],
    },
    // 13: Gritty & grounded
    ConceptDef {
        label: "Gritty & grounded",
        terms: &[
            ("gritty", 3.0), ("grounded", 2.2), ("raw", 1.8), ("unflinching", 2.2),
            ("street-level", 2.4), ("street level", 2.4), ("hard-hitting", 2.2),
            ("brutal", 1.9), ("stark", 1.8), ("realistic", 1.9), ("naturalistic", 2.0),
            ("working class", 1.8), ("blue collar", 1.8), ("bleak", 1.8), ("harsh", 1.6),
            ("authentic", 1.4), ("urban decay", 2.2), ("seedy", 1.9),
        ],
        genre_bits: GENRE_CRIME | GENRE_DRAMA,
        tmdb_kw: &[],
    },
    // 14: Dark fantasy
    ConceptDef {
        label: "Dark fantasy",
        terms: &[
            ("dark fantasy", 3.6), ("grimdark", 3.2), ("cursed", 2.0), ("demon", 2.0),
            ("demons", 2.0), ("demonic", 2.2), ("necromancer", 2.6), ("dark magic", 2.4),
            ("bloodline", 1.8), ("monster hunter", 2.2), ("shadow realm", 2.2),
            ("fallen kingdom", 2.2), ("witcher", 2.4), ("berserk", 2.4), ("eclipse", 1.4),
            ("abyss", 1.8), ("corrupted", 1.5), ("sorcery", 1.7), ("slayer", 1.8),
        ],
        genre_bits: GENRE_FANTASY,
        tmdb_kw: &[177972],
    },
    // 15: Epic fantasy & myth
    ConceptDef {
        label: "Epic fantasy & myth",
        terms: &[
            ("fantasy", 2.2), ("high fantasy", 3.0), ("epic fantasy", 3.0), ("magic", 1.9),
            ("magical", 1.8), ("wizard", 2.2), ("dragon", 2.2), ("dragons", 2.2),
            ("kingdom", 1.8), ("quest", 1.9), ("prophecy", 2.0), ("elf", 2.0),
            ("sword", 1.6), ("realm", 1.8), ("mythical", 2.0), ("mythology", 2.0),
            ("enchanted", 1.8), ("throne", 1.6), ("medieval", 1.5), ("legend", 1.4),
            ("fable", 1.6), ("sorcerer", 2.0),
        ],
        genre_bits: GENRE_FANTASY | GENRE_ADVENTURE,
        tmdb_kw: &[2343, 12554],
    },
    // 16: Cosmic & eldritch horror
    ConceptDef {
        label: "Horror & eldritch dread",
        terms: &[
            ("cosmic horror", 3.4), ("lovecraft", 3.2), ("lovecraftian", 3.2), ("eldritch", 3.0),
            ("horror", 2.4), ("terrifying", 2.2), ("nightmare", 2.0), ("haunted", 2.2),
            ("ghost", 1.9), ("possession", 2.2), ("exorcism", 2.4), ("creepy", 2.0),
            ("macabre", 2.2), ("eerie", 1.9), ("slasher", 2.4), ("scary", 2.0),
            ("terror", 1.9), ("vampire", 1.9), ("ancient evil", 2.4), ("cult", 1.6),
            ("ritual", 1.6), ("bloodcurdling", 2.2), ("gore", 2.0),
        ],
        genre_bits: GENRE_HORROR,
        tmdb_kw: &[10224, 162846],
    },
    // 17: Tournament & rivalry arc
    ConceptDef {
        label: "Tournament & rivalry arc",
        terms: &[
            ("tournament", 3.6), ("tournament arc", 4.0), ("bracket", 2.4),
            ("arena", 2.2), ("duel", 2.0), ("sparring", 2.2), ("championship", 2.0),
            ("martial arts tournament", 3.6), ("fighting tournament", 3.6),
            ("battle royale", 2.8), ("death game", 2.4), ("competition", 1.6),
            ("rival", 2.0), ("rivalry", 2.2), ("rivalries", 2.2), ("training arc", 2.8),
            ("exam", 1.6), ("grand prix", 2.0), ("ring", 1.2), ("fighter", 1.7),
            ("fighters", 1.7), ("power scaling", 2.4), ("rank up", 2.0), ("combat", 1.2),
        ],
        genre_bits: GENRE_ACTION,
        tmdb_kw: &[779, 10292],
    },
    // 18: Hype sakuga & kinetic animation
    ConceptDef {
        label: "Hype sakuga & animation",
        terms: &[
            ("sakuga", 3.8), ("hype", 2.6), ("god-tier animation", 3.6), ("fluid animation", 3.0),
            ("breathtaking animation", 3.0), ("shonen", 2.8), ("shounen", 2.8),
            ("battle shonen", 3.4), ("epic fight", 2.6), ("epic battles", 2.6),
            ("boss fight", 2.4), ("power up", 2.2), ("transformation", 1.8),
            ("ufotable", 2.6), ("mappa", 2.6), ("wit studio", 2.4), ("bones", 1.8),
            ("madhouse", 2.4), ("trigger", 2.0), ("kyoto animation", 2.4),
            ("anime", 1.5), ("animation", 1.2), ("battles", 1.4), ("kinetic", 1.8),
        ],
        genre_bits: GENRE_ANIMATION,
        tmdb_kw: &[210024],
    },
    // 19: Mecha & giant robots
    ConceptDef {
        label: "Mecha & giant robots",
        terms: &[
            ("mecha", 3.6), ("mech", 2.8), ("gundam", 3.0), ("evangelion", 2.8),
            ("giant robot", 3.0), ("giant robots", 3.0), ("robot", 1.8), ("robots", 1.8),
            ("cockpit", 2.0), ("pilot", 1.4), ("jaeger", 2.6), ("mobile suit", 3.0),
            ("exo-suit", 2.4), ("armored", 1.5), ("mech suit", 2.8),
        ],
        genre_bits: GENRE_SCIFI | GENRE_ANIMATION,
        tmdb_kw: &[9826, 14544],
    },
    // 20: Isekai & portal fantasy
    ConceptDef {
        label: "Isekai & portal fantasy",
        terms: &[
            ("isekai", 3.8), ("another world", 2.8), ("reincarnated", 2.8), ("reincarnation", 2.6),
            ("transported", 2.0), ("dungeon", 2.4), ("guild", 2.2), ("level up", 2.4),
            ("rpg", 2.2), ("summoned", 2.0), ("adventurer", 2.0), ("portal fantasy", 3.0),
            ("demon lord", 2.6), ("overpowered", 2.2), ("fantasy world", 2.4),
        ],
        genre_bits: GENRE_FANTASY | GENRE_ANIMATION,
        tmdb_kw: &[],
    },
    // 21: Mature seinen depth
    ConceptDef {
        label: "Mature seinen depth",
        terms: &[
            ("seinen", 3.4), ("josei", 3.0), ("mature anime", 3.2), ("dark anime", 3.0),
            ("psychological anime", 3.2), ("philosophical anime", 3.2), ("adult animation", 2.6),
            ("deconstruction", 2.4), ("tragic hero", 2.0), ("prestige anime", 2.8),
            ("moral ambiguity", 2.2), ("denpa", 2.8), ("existential anime", 3.0),
        ],
        genre_bits: GENRE_ANIMATION,
        tmdb_kw: &[],
    },
    // 22: Cozy & slice of life
    ConceptDef {
        label: "Cozy & slice of life",
        terms: &[
            ("cozy", 3.4), ("cosy", 3.4), ("comfy", 3.2), ("slice of life", 3.6),
            ("slice-of-life", 3.6), ("iyashikei", 3.8), ("wholesome", 2.8), ("comforting", 2.6),
            ("gentle", 2.2), ("warm", 1.8), ("relaxing", 2.6), ("soothing", 2.6),
            ("heartwarming", 2.4), ("feel-good", 2.6), ("feel good", 2.6), ("feelgood", 2.6),
            ("charming", 1.8), ("cafe", 1.8), ("bakery", 2.0), ("countryside", 2.0),
            ("peaceful", 2.2), ("tranquil", 2.2), ("healing", 2.0), ("chill", 2.0),
            ("low stakes", 2.4), ("daily life", 2.4), ("hangout", 2.0), ("tea", 1.4),
        ],
        genre_bits: GENRE_COMEDY | GENRE_FAMILY,
        tmdb_kw: &[9914],
    },
    // 23: Coming of age
    ConceptDef {
        label: "Coming of age",
        terms: &[
            ("coming of age", 3.4), ("coming-of-age", 3.4), ("teenager", 2.0), ("teen", 1.8),
            ("high school", 2.2), ("youth", 1.9), ("adolescence", 2.2), ("growing up", 2.4),
            ("first love", 2.0), ("summer vacation", 2.0), ("graduation", 1.8),
            ("school life", 2.2), ("friendship", 1.6), ("boarding school", 2.0),
            ("college", 1.6), ("young adult", 1.8), ("rite of passage", 2.4),
        ],
        genre_bits: GENRE_DRAMA,
        tmdb_kw: &[10683],
    },
    // 24: Cathartic & emotional
    ConceptDef {
        label: "Cathartic & emotional",
        terms: &[
            ("cathartic", 3.4), ("emotional", 2.6), ("tearjerker", 3.2), ("heartbreaking", 2.8),
            ("poignant", 2.6), ("bittersweet", 2.6), ("grief", 2.2), ("mourning", 2.2),
            ("redemption", 2.0), ("forgiveness", 2.0), ("moving", 1.8), ("tender", 2.0),
            ("loss", 1.5), ("tragedy", 2.2), ("tragic", 2.0), ("cry", 1.8), ("crying", 1.8),
            ("soul-stirring", 2.8), ("profound", 1.8), ("devastating", 2.2), ("melancholic", 1.8),
        ],
        genre_bits: GENRE_DRAMA,
        tmdb_kw: &[],
    },
    // 25: Romance & longing
    ConceptDef {
        label: "Romance & longing",
        terms: &[
            ("romance", 3.0), ("romantic", 2.8), ("love story", 3.0), ("lovers", 2.2),
            ("chemistry", 1.8), ("longing", 2.2), ("yearning", 2.4), ("soulmate", 2.4),
            ("affair", 2.0), ("heartbreak", 2.2), ("courtship", 2.2), ("wedding", 1.8),
            ("passionate", 2.0), ("forbidden love", 2.8), ("rom-com", 2.8), ("romcom", 2.8),
            ("crush", 1.8), ("fall in love", 2.6), ("sweethearts", 2.4), ("love", 1.4),
        ],
        genre_bits: GENRE_ROMANCE,
        tmdb_kw: &[9840],
    },
    // 26: Witty satire & sharp humor
    ConceptDef {
        label: "Witty satire & humor",
        terms: &[
            ("satire", 3.2), ("satirical", 3.2), ("witty", 2.6), ("dark comedy", 3.0),
            ("black comedy", 3.0), ("irony", 2.0), ("ironic", 2.0), ("parody", 2.4),
            ("spoof", 2.2), ("absurd", 2.2), ("absurdist", 2.6), ("deadpan", 2.6),
            ("farce", 2.4), ("comedy", 2.0), ("hilarious", 2.4), ("funny", 2.2),
            ("laugh", 1.8), ("quirky", 2.0), ("irreverent", 2.2), ("stand-up", 2.4),
            ("sarcastic", 2.0), ("razor-sharp", 2.2),
        ],
        genre_bits: GENRE_COMEDY,
        tmdb_kw: &[9716, 10123],
    },
    // 27: Espionage & spycraft
    ConceptDef {
        label: "Espionage & spycraft",
        terms: &[
            ("espionage", 3.4), ("spy", 2.8), ("spycraft", 3.2), ("cold war", 2.6),
            ("secret agent", 2.8), ("undercover", 2.2), ("mole", 2.0), ("double agent", 2.8),
            ("cia", 2.0), ("mi6", 2.2), ("kgb", 2.2), ("covert", 2.2), ("tradecraft", 2.8),
            ("intelligence", 1.6), ("geopolitical", 2.2), ("shadow ops", 2.4), ("agent", 1.4),
        ],
        genre_bits: GENRE_THRILLER | GENRE_ACTION,
        tmdb_kw: &[470],
    },
    // 28: War & battlefield
    ConceptDef {
        label: "War & battlefield drama",
        terms: &[
            ("war", 2.4), ("battlefield", 2.8), ("soldier", 2.4), ("soldiers", 2.4),
            ("platoon", 2.6), ("sniper", 2.4), ("trenches", 2.6), ("world war", 2.8),
            ("wwii", 2.6), ("ww2", 2.6), ("vietnam", 2.4), ("military", 2.0),
            ("anti-war", 2.8), ("frontline", 2.4), ("army", 1.8), ("battalion", 2.4),
            ("wartime", 2.4), ("marines", 2.0), ("guerrilla", 2.2),
        ],
        genre_bits: GENRE_WAR,
        tmdb_kw: &[1956, 2504],
    },
    // 29: Historical & period drama
    ConceptDef {
        label: "Historical & period drama",
        terms: &[
            ("historical", 2.6), ("period piece", 3.0), ("period drama", 3.0), ("biopic", 2.8),
            ("biography", 2.4), ("true story", 2.2), ("victorian", 2.4), ("renaissance", 2.4),
            ("ancient rome", 2.6), ("dynasty", 2.2), ("empire", 1.8), ("revolution", 1.8),
            ("monarchy", 2.2), ("costume drama", 2.8), ("19th century", 2.4), ("18th century", 2.4),
            ("century", 1.4), ("history", 1.8), ("feudal", 2.0),
        ],
        genre_bits: GENRE_HISTORY,
        tmdb_kw: &[9672, 5565],
    },
    // 30: Political intrigue & power
    ConceptDef {
        label: "Political intrigue & power",
        terms: &[
            ("political", 2.6), ("politics", 2.4), ("power struggle", 2.8), ("succession", 2.6),
            ("senate", 2.2), ("president", 1.8), ("parliament", 2.2), ("corruption", 2.2),
            ("coup", 2.4), ("oligarchy", 2.4), ("corporate", 2.0), ("boardroom", 2.4),
            ("billionaire", 2.0), ("wall street", 2.6), ("palace intrigue", 3.0),
            ("intrigue", 2.0), ("power", 1.1), ("dynasty", 1.8), ("lobbyist", 2.2),
        ],
        genre_bits: GENRE_DRAMA,
        tmdb_kw: &[6078],
    },
    // 31: Legal & courtroom
    ConceptDef {
        label: "Legal & courtroom drama",
        terms: &[
            ("courtroom", 3.4), ("lawyer", 2.6), ("attorney", 2.6), ("trial", 2.2),
            ("verdict", 2.4), ("jury", 2.6), ("judge", 2.0), ("prosecutor", 2.6),
            ("lawsuit", 2.4), ("legal", 2.2), ("testimony", 2.2), ("justice", 1.5),
            ("cross-examination", 2.8), ("defense attorney", 2.8),
        ],
        genre_bits: GENRE_DRAMA | GENRE_CRIME,
        tmdb_kw: &[10909],
    },
    // 32: Medical & scientific quest
    ConceptDef {
        label: "Science & medical drama",
        terms: &[
            ("hospital", 2.4), ("doctor", 2.0), ("surgeon", 2.4), ("medical", 2.4),
            ("scientist", 2.2), ("laboratory", 2.2), ("research", 1.8), ("physics", 2.2),
            ("mathematics", 2.2), ("invention", 2.0), ("genius", 1.8), ("breakthrough", 2.0),
            ("experiment", 1.9), ("virus", 1.8), ("pandemic", 2.0), ("plague", 1.8),
        ],
        genre_bits: GENRE_DRAMA | GENRE_SCIFI,
        tmdb_kw: &[],
    },
    // 33: Music & artistic obsession
    ConceptDef {
        label: "Music & artistic craft",
        terms: &[
            ("music", 2.4), ("musician", 2.6), ("band", 2.0), ("jazz", 2.6), ("orchestra", 2.6),
            ("symphony", 2.6), ("singer", 2.2), ("concert", 2.2), ("opera", 2.4),
            ("dancer", 2.2), ("ballet", 2.4), ("painter", 2.4), ("artist", 2.0),
            ("filmmaker", 2.2), ("theater", 2.0), ("musical", 2.6), ("drummer", 2.4),
            ("piano", 2.2), ("prodigy", 2.0), ("song", 1.6), ("soundtrack", 1.6),
        ],
        genre_bits: GENRE_MUSIC,
        tmdb_kw: &[4344],
    },
    // 34: Sports & underdog triumph
    ConceptDef {
        label: "Sports & underdog grit",
        terms: &[
            ("sports", 2.8), ("athlete", 2.6), ("coach", 2.4), ("underdog", 2.8),
            ("stadium", 2.2), ("olympics", 2.6), ("racing", 2.4), ("motorsport", 2.6),
            ("basketball", 2.6), ("football", 2.4), ("soccer", 2.6), ("baseball", 2.6),
            ("hockey", 2.6), ("tennis", 2.6), ("boxing", 2.6), ("boxer", 2.6),
            ("wrestling", 2.4), ("mma", 2.6), ("comeback", 2.0), ("locker room", 2.2),
            ("championship", 1.8), ("team", 1.2),
        ],
        genre_bits: 0,
        tmdb_kw: &[6075],
    },
    // 35: Western & frontier
    ConceptDef {
        label: "Western & frontier",
        terms: &[
            ("western", 3.2), ("neo-western", 3.4), ("cowboy", 2.8), ("outlaw", 2.6),
            ("frontier", 2.6), ("sheriff", 2.4), ("saloon", 2.6), ("bounty hunter", 2.8),
            ("gunslinger", 3.0), ("wild west", 3.0), ("ranch", 2.0), ("desert", 1.6),
            ("borderland", 2.2), ("posse", 2.4), ("horseback", 2.0), ("dusty", 1.6),
        ],
        genre_bits: GENRE_WESTERN,
        tmdb_kw: &[9714],
    },
    // 36: Road trip & odyssey
    ConceptDef {
        label: "Road trip & odyssey",
        terms: &[
            ("road trip", 3.2), ("road movie", 3.2), ("odyssey", 2.8), ("journey", 1.9),
            ("wanderer", 2.2), ("drifter", 2.4), ("nomad", 2.4), ("highway", 2.0),
            ("cross-country", 2.6), ("voyage", 2.2), ("pilgrimage", 2.4), ("trek", 2.0),
            ("travel", 1.6), ("hitchhike", 2.2), ("escape", 1.4),
        ],
        genre_bits: GENRE_ADVENTURE,
        tmdb_kw: &[7312],
    },
    // 37: Family & ensemble saga
    ConceptDef {
        label: "Family & ensemble saga",
        terms: &[
            ("family", 2.0), ("generational", 2.4), ("siblings", 2.2), ("father", 1.6),
            ("mother", 1.6), ("daughter", 1.5), ("son", 1.4), ("ensemble", 2.0),
            ("dysfunctional family", 2.8), ("inheritance", 2.0), ("reunion", 1.8),
            ("marriage", 1.8), ("domestic drama", 2.6), ("family saga", 2.8),
        ],
        genre_bits: GENRE_FAMILY | GENRE_DRAMA,
        tmdb_kw: &[],
    },
    // 38: Buddy & dynamic duo
    ConceptDef {
        label: "Buddy & found family",
        terms: &[
            ("buddy", 2.8), ("duo", 2.2), ("partners", 1.9), ("bromance", 2.6),
            ("odd couple", 2.8), ("mismatched", 2.4), ("sidekick", 2.2), ("team-up", 2.4),
            ("banter", 2.4), ("camaraderie", 2.4), ("found family", 3.0), ("misfits", 2.4),
            ("ragtag", 2.4), ("friendship", 1.5),
        ],
        genre_bits: GENRE_COMEDY | GENRE_ACTION,
        tmdb_kw: &[],
    },
    // 39: Superhero & vigilante mythos
    ConceptDef {
        label: "Superhero & vigilante",
        terms: &[
            ("superhero", 3.4), ("superheroes", 3.4), ("superpowers", 2.8), ("superpower", 2.8),
            ("mutant", 2.2), ("comic book", 2.4), ("secret identity", 2.6), ("villain", 1.8),
            ("origin story", 2.2), ("metahuman", 2.6), ("masked vigilante", 2.8),
            ("marvel", 2.0), ("dc", 1.6), ("avenger", 2.2), ("gotham", 2.4),
        ],
        genre_bits: GENRE_ACTION | GENRE_SCIFI,
        tmdb_kw: &[9715],
    },
    // 40: Monsters & kaiju
    ConceptDef {
        label: "Monsters & kaiju",
        terms: &[
            ("kaiju", 3.6), ("monster", 2.4), ("monsters", 2.4), ("creature", 2.2),
            ("beast", 2.0), ("dinosaur", 2.6), ("shark", 2.2), ("predator", 2.0),
            ("rampage", 2.2), ("godzilla", 3.0), ("werewolf", 2.4), ("giant monster", 3.2),
        ],
        genre_bits: GENRE_SCIFI | GENRE_HORROR,
        tmdb_kw: &[1299],
    },
    // 41: Occult & supernatural
    ConceptDef {
        label: "Occult & supernatural",
        terms: &[
            ("supernatural", 2.8), ("occult", 3.0), ("paranormal", 2.8), ("psychic", 2.4),
            ("telekinesis", 2.6), ("spirit", 1.8), ("spirits", 1.8), ("afterlife", 2.4),
            ("angel", 1.8), ("devil", 2.0), ("witch", 2.2), ("witchcraft", 2.6),
            ("coven", 2.6), ("curse", 2.0), ("mystic", 2.2), ("limbo", 2.0),
        ],
        genre_bits: GENRE_FANTASY | GENRE_MYSTERY,
        tmdb_kw: &[6152],
    },
    // 42: True crime & investigative doc
    ConceptDef {
        label: "Documentary & true crime",
        terms: &[
            ("documentary", 3.2), ("docuseries", 3.2), ("true crime", 3.2), ("investigative", 2.4),
            ("expose", 2.4), ("scandal", 2.0), ("whistleblower", 2.6), ("journalism", 2.4),
            ("journalist", 2.2), ("reporter", 2.0), ("interview", 1.8), ("non-fiction", 2.6),
            ("real-life", 2.0), ("archive", 1.6), ("unsolved", 2.0),
        ],
        genre_bits: GENRE_DOCUMENTARY,
        tmdb_kw: &[187056],
    },
    // 43: Prestige auteur craft
    ConceptDef {
        label: "Prestige auteur craft",
        terms: &[
            ("auteur", 3.2), ("arthouse", 3.2), ("art house", 3.2), ("criterion", 3.0),
            ("palme d'or", 3.0), ("oscar", 2.0), ("academy award", 2.2), ("masterwork", 2.8),
            ("masterpiece", 2.4), ("prestige", 2.4), ("visionary", 2.4), ("acclaimed", 2.0),
            ("minimalist", 2.2), ("cinematography", 2.2), ("visual poetry", 2.8),
            ("slow cinema", 2.8), ("festival", 1.6), ("award-winning", 2.0),
        ],
        genre_bits: GENRE_DRAMA,
        tmdb_kw: &[],
    },
    // 44: Visual spectacle & eye-candy
    ConceptDef {
        label: "Visual spectacle",
        terms: &[
            ("spectacle", 2.8), ("visually stunning", 3.2), ("eye candy", 3.0), ("eye-candy", 3.0),
            ("gorgeous", 2.4), ("breathtaking", 2.4), ("imax", 2.6), ("sweeping", 2.2),
            ("lush", 2.2), ("vibrant", 2.2), ("panoramic", 2.4), ("epic scale", 2.6),
            ("blockbuster", 2.0), ("stunning", 1.9), ("cinematic", 1.8), ("epic", 1.7),
            ("color grading", 2.4), ("neon visuals", 2.6),
        ],
        genre_bits: GENRE_ADVENTURE | GENRE_SCIFI,
        tmdb_kw: &[],
    },
    // 45: Claustrophobic & single-location
    ConceptDef {
        label: "Claustrophobic tension",
        terms: &[
            ("claustrophobic", 3.4), ("single location", 3.2), ("locked room", 3.2),
            ("bottle episode", 3.0), ("submarine", 2.6), ("cabin", 2.0), ("elevator", 2.2),
            ("interrogation", 2.2), ("confined", 2.4), ("isolated", 2.2), ("snowed in", 2.8),
            ("chamber drama", 2.8), ("trapped", 1.8), ("remote island", 2.2),
        ],
        genre_bits: GENRE_THRILLER,
        tmdb_kw: &[],
    },
    // 46: Tech, hackers & digital thrillers
    ConceptDef {
        label: "Tech & hacker thriller",
        terms: &[
            ("hacker", 3.2), ("hacking", 3.0), ("cyber", 2.4), ("algorithm", 2.4),
            ("startup", 2.4), ("silicon valley", 2.8), ("surveillance", 2.2),
            ("social media", 2.2), ("internet", 1.8), ("dark web", 2.8), ("encryption", 2.4),
            ("drone", 1.8), ("digital", 1.6), ("software", 2.0), ("programmer", 2.4),
        ],
        genre_bits: GENRE_THRILLER | GENRE_SCIFI,
        tmdb_kw: &[2157],
    },
    // 47: Folk & gothic eerie
    ConceptDef {
        label: "Gothic & folk eerie",
        terms: &[
            ("gothic", 3.2), ("folk horror", 3.6), ("folklore", 2.8), ("pagan", 2.6),
            ("manor", 2.4), ("mansion", 2.0), ("candlelit", 2.4), ("haunted house", 2.6),
            ("ancestral", 2.2), ("estate", 1.8), ("moor", 2.2), ("village", 1.5),
            ("superstition", 2.4), ("brooding", 1.6), ("vampire", 1.6),
        ],
        genre_bits: GENRE_HORROR | GENRE_MYSTERY,
        tmdb_kw: &[],
    },
    // 48: Crime procedural & detective beat
    ConceptDef {
        label: "Detective & crime beat",
        terms: &[
            ("police", 2.2), ("precinct", 2.6), ("homicide", 2.8), ("detective", 2.2),
            ("cop", 2.0), ("fbi", 2.4), ("task force", 2.4), ("serial killer", 3.0),
            ("profiler", 2.8), ("manhunt", 2.6), ("undercover cop", 2.6), ("narcotics", 2.4),
            ("wiretap", 2.6), ("crime scene", 2.6), ("procedural", 2.6),
        ],
        genre_bits: GENRE_CRIME | GENRE_MYSTERY,
        tmdb_kw: &[6149, 10714],
    },
    // 49: Morally gray antihero
    ConceptDef {
        label: "Morally gray antihero",
        terms: &[
            ("antihero", 3.2), ("anti-hero", 3.2), ("flawed protagonist", 2.8),
            ("villain protagonist", 3.0), ("ruthless ambition", 2.6), ("double life", 2.4),
            ("criminal mastermind", 2.6), ("hubris", 2.4), ("corrupt", 1.9),
            ("descent", 2.0), ("dark arc", 2.6), ("morally", 1.8), ("greed", 1.8),
        ],
        genre_bits: GENRE_CRIME | GENRE_DRAMA,
        tmdb_kw: &[2095],
    },
    // 50: Dystopia & rebellion
    ConceptDef {
        label: "Dystopia & rebellion",
        terms: &[
            ("rebellion", 2.8), ("resistance", 2.4), ("uprising", 2.8), ("revolution", 2.4),
            ("totalitarian", 2.8), ("authoritarian", 2.6), ("oppressed", 2.4),
            ("freedom fighter", 2.8), ("regime", 2.4), ("tyranny", 2.6),
            ("surveillance state", 3.0), ("rebel", 2.2), ("dictatorship", 2.6), ("dystopia", 2.4),
        ],
        genre_bits: GENRE_SCIFI | GENRE_ACTION,
        tmdb_kw: &[4565],
    },
    // 51: Dreamy & whimsical
    ConceptDef {
        label: "Dreamy & whimsical",
        terms: &[
            ("whimsical", 3.4), ("dreamy", 3.0), ("magical realism", 3.4), ("fairy tale", 2.8),
            ("enchanting", 2.6), ("poetic", 2.4), ("wonder", 2.0), ("pastel", 2.2),
            ("imaginative", 2.2), ("storybook", 2.6), ("miyazaki", 3.0), ("ghibli", 3.0),
            ("fantastical", 2.4), ("quirky", 1.8), ("lyrical", 2.4), ("nostalgic", 1.8),
        ],
        genre_bits: GENRE_FANTASY | GENRE_ANIMATION,
        tmdb_kw: &[],
    },
    // 52: Samurai, wuxia & martial arts
    ConceptDef {
        label: "Samurai & martial arts",
        terms: &[
            ("samurai", 3.4), ("ronin", 3.4), ("katana", 3.0), ("shinobi", 3.2),
            ("ninja", 2.8), ("dojo", 2.8), ("kung fu", 3.2), ("wuxia", 3.4),
            ("martial arts", 3.0), ("martial artist", 3.0), ("swordplay", 2.6),
            ("shaolin", 3.0), ("sensei", 2.6), ("bushido", 3.2), ("yakuza", 2.8), ("triad", 2.6),
        ],
        genre_bits: GENRE_ACTION,
        tmdb_kw: &[779, 1462],
    },
    // 53: Apocalypse & infection
    ConceptDef {
        label: "Post-apocalyptic & outbreak",
        terms: &[
            ("zombie", 3.2), ("zombies", 3.2), ("infected", 2.6), ("undead", 2.8),
            ("apocalypse", 2.8), ("post-apocalyptic", 3.2), ("post apocalyptic", 3.2),
            ("outbreak", 2.4), ("quarantine", 2.4), ("wasteland", 2.8), ("scavenger", 2.4),
            ("fallout", 2.4), ("doomsday", 2.6), ("end of the world", 2.8),
        ],
        genre_bits: GENRE_HORROR | GENRE_SCIFI,
        tmdb_kw: &[12377, 4458],
    },
    // 54: Adventure & treasure hunt
    ConceptDef {
        label: "Adventure & expedition",
        terms: &[
            ("adventure", 2.2), ("treasure", 2.6), ("explorer", 2.6), ("jungle", 2.2),
            ("temple", 2.0), ("pirate", 2.6), ("pirates", 2.6), ("archaeology", 2.8),
            ("globe-trotting", 2.8), ("swashbuckling", 3.0), ("daring", 1.8),
            ("artifact", 2.2), ("lost city", 2.8), ("expedition", 2.2), ("island", 1.4),
        ],
        genre_bits: GENRE_ADVENTURE,
        tmdb_kw: &[],
    },
    // 55: Culinary & kitchen craft
    ConceptDef {
        label: "Culinary & food craft",
        terms: &[
            ("chef", 3.2), ("restaurant", 2.8), ("cooking", 2.8), ("culinary", 3.2),
            ("kitchen", 2.4), ("food", 2.0), ("gourmet", 2.8), ("recipe", 2.4),
            ("michelin", 3.0), ("dining", 2.2), ("ramen", 2.8), ("wine", 2.0), ("bakery", 2.4),
        ],
        genre_bits: 0,
        tmdb_kw: &[10637],
    },
    // 56: Retro nostalgia & synthwave
    ConceptDef {
        label: "Retro & synthwave vibe",
        terms: &[
            ("retro", 3.0), ("nostalgia", 2.8), ("nostalgic", 2.8), ("synthwave", 3.4),
            ("synth", 2.4), ("cassette", 2.6), ("arcade", 2.6), ("vhs", 2.8),
            ("analog", 2.2), ("vintage", 2.4), ("throwback", 2.6), ("old school", 2.4),
            ("classic vibe", 2.2), ("neon 80s", 3.0),
        ],
        genre_bits: 0,
        tmdb_kw: &[],
    },
    // 57: Intimate character study
    ConceptDef {
        label: "Intimate character study",
        terms: &[
            ("character study", 3.4), ("introspection", 2.6), ("introspective", 2.6),
            ("identity", 1.9), ("alienation", 2.4), ("loneliness", 2.4), ("lonely", 2.0),
            ("existential crisis", 2.8), ("self-discovery", 2.4), ("inner turmoil", 2.6),
            ("nuanced", 2.2), ("human nature", 2.4), ("vulnerability", 2.2), ("trauma", 2.0),
            ("intimate", 2.2), ("portrait", 1.8), ("personal", 1.3),
        ],
        genre_bits: GENRE_DRAMA,
        tmdb_kw: &[],
    },
    // 58: High-stakes games & strategy
    ConceptDef {
        label: "Strategy & battle of wits",
        terms: &[
            ("poker", 2.8), ("casino", 2.6), ("gamble", 2.6), ("gambling", 2.6),
            ("chess", 2.8), ("strategy", 2.2), ("strategic", 2.2), ("battle of wits", 3.4),
            ("outsmart", 2.6), ("intellect", 2.2), ("bluff", 2.6), ("game theory", 3.0),
            ("death game", 2.8), ("survival game", 2.8), ("mastermind", 2.0), ("genius", 1.6),
        ],
        genre_bits: GENRE_THRILLER,
        tmdb_kw: &[],
    },
    // 59: Nature & wilderness
    ConceptDef {
        label: "Nature & wilderness",
        terms: &[
            ("nature", 2.6), ("wildlife", 3.0), ("ocean", 2.2), ("mountain", 2.2),
            ("forest", 2.0), ("arctic", 2.6), ("glacier", 2.6), ("savanna", 2.8),
            ("ecological", 2.6), ("environment", 2.0), ("planet earth", 3.0),
            ("animal", 1.8), ("animals", 1.8), ("wilderness", 2.4), ("jungle", 1.8),
        ],
        genre_bits: GENRE_DOCUMENTARY,
        tmdb_kw: &[18330],
    },
    // 60: Late-night urban underworld
    ConceptDef {
        label: "Late-night urban vibe",
        terms: &[
            ("nightlife", 2.8), ("midnight", 2.4), ("neon streets", 3.0), ("underground club", 2.8),
            ("alleys", 2.4), ("urban", 1.8), ("metropolitan", 2.0), ("city at night", 3.0),
            ("after hours", 2.8), ("sleepless", 2.4), ("taxi", 2.2), ("tokyo night", 3.0),
            ("concrete jungle", 2.6), ("neon-lit", 2.8), ("neon lit", 2.8), ("late night", 2.6),
        ],
        genre_bits: GENRE_CRIME,
        tmdb_kw: &[],
    },
    // 61: Binge-worthy cliffhanger pacing
    ConceptDef {
        label: "Fast-paced & bingeable",
        terms: &[
            ("binge", 3.0), ("bingeable", 3.2), ("binge-worthy", 3.2), ("addictive", 2.6),
            ("cliffhanger", 2.8), ("fast-paced", 3.0), ("fast paced", 3.0), ("brisk", 2.2),
            ("punchy", 2.2), ("rollercoaster", 2.6), ("propulsive", 2.6), ("twisty", 2.6),
            ("page-turner", 2.8), ("compulsive", 2.4), ("relentless pace", 2.6),
        ],
        genre_bits: GENRE_THRILLER,
        tmdb_kw: &[],
    },
    // 62: Social critique & class allegory
    ConceptDef {
        label: "Social critique & allegory",
        terms: &[
            ("class warfare", 3.2), ("inequality", 2.8), ("capitalism", 2.8), ("allegory", 2.8),
            ("social commentary", 3.0), ("social critique", 3.2), ("privilege", 2.4),
            ("systemic", 2.4), ("elites", 2.2), ("wealth", 1.8), ("institutional", 2.2),
            ("propaganda", 2.4), ("media literacy", 2.8), ("class", 1.4), ("society", 1.4),
        ],
        genre_bits: GENRE_DRAMA,
        tmdb_kw: &[],
    },
    // 63: Uplifting & inspiring
    ConceptDef {
        label: "Uplifting & inspiring",
        terms: &[
            ("inspiring", 3.0), ("inspirational", 3.0), ("uplifting", 3.2), ("hopeful", 2.6),
            ("triumphant", 2.8), ("triumph", 2.4), ("courage", 2.2), ("perseverance", 2.6),
            ("optimism", 2.6), ("optimistic", 2.6), ("joyful", 2.6), ("joy", 2.0),
            ("spirit", 1.5), ("overcome", 2.0), ("dream big", 2.6), ("heartfelt", 2.4),
        ],
        genre_bits: GENRE_DRAMA | GENRE_FAMILY,
        tmdb_kw: &[],
    },
];

// Built-in high-value TMDB keyword ID -> semantic phrase lookup (supplemented by app.kw_cache)
fn known_tmdb_keyword(id: i64) -> Option<&'static str> {
    match id {
        310 => Some("artificial intelligence"),
        470 => Some("spy espionage"),
        642 => Some("robbery heist"),
        703 => Some("detective noir mystery"),
        779 => Some("martial arts tournament"),
        782 => Some("assassin hitman action"),
        1299 => Some("monster kaiju"),
        1462 => Some("samurai katana"),
        1566 => Some("dream surreal mind-bending"),
        1930 => Some("amnesia unreliable narrator"),
        1956 => Some("world war battlefield"),
        2095 => Some("antihero morally gray"),
        2157 => Some("hacker cyber thriller"),
        2343 => Some("magic fantasy"),
        2504 => Some("war military"),
        4344 => Some("musical music"),
        4379 => Some("time travel paradox mind-bending"),
        4458 => Some("post-apocalyptic wasteland"),
        4565 => Some("dystopia cyberpunk rebellion"),
        5565 => Some("biography biopic historical"),
        6075 => Some("sports athlete underdog"),
        6078 => Some("politics political intrigue"),
        6149 => Some("police detective procedural"),
        6152 => Some("supernatural occult"),
        7312 => Some("road trip journey"),
        9672 => Some("based on true story historical"),
        9714 => Some("western frontier cowboy"),
        9715 => Some("superhero vigilante"),
        9716 => Some("stand-up comedy witty"),
        9748 => Some("revenge vendetta"),
        9826 => Some("mecha robot"),
        9840 => Some("romance love story"),
        9882 => Some("space interstellar"),
        9914 => Some("slice of life cozy"),
        10051 => Some("heist crime caper"),
        10085 => Some("hallucination unreliable narrator"),
        10123 => Some("dark comedy satire"),
        10224 => Some("haunted ghost horror"),
        10292 => Some("fighting tournament arena"),
        10349 => Some("survival high stakes"),
        10391 => Some("mafia gangster crime"),
        10637 => Some("food chef culinary"),
        10683 => Some("coming of age youth"),
        10714 => Some("serial killer psychological thriller"),
        10909 => Some("lawyer courtroom legal"),
        12190 => Some("cyberpunk neon futuristic"),
        12377 => Some("zombie outbreak apocalypse"),
        12554 => Some("dragon epic fantasy"),
        12565 => Some("psychological thriller suspense"),
        14544 => Some("robot mecha sci-fi"),
        156075 => Some("neo-noir detective"),
        161176 => Some("space opera galaxy"),
        162846 => Some("cosmic horror eldritch"),
        177972 => Some("dark fantasy demon"),
        187056 => Some("true crime documentary"),
        207268 => Some("mind-bending twist"),
        210024 => Some("anime sakuga"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 2. Natural-Language Vibe Query Parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ParsedVibeQuery {
    pub raw: String,
    pub semantic_text: String,
    pub kind: Option<String>, // "movie" | "series" | "anime"
    pub anime_only: bool,
    pub exclude_anime: bool,
    pub min_runtime_min: Option<u16>,
    pub max_runtime_min: Option<u16>,
    pub require_4k: bool,
    pub require_hdr: bool,
    pub require_dolby: bool,
    pub require_dub: bool,
    pub year_min: Option<i32>,
    pub year_max: Option<i32>,
    pub min_rating: Option<f32>,
    pub exclude_terms: Vec<String>,
}

fn canonical_negation_term(raw: &str) -> String {
    let low = raw.trim().to_ascii_lowercase();
    match low.as_str() {
        "horrors" | "scary" | "gore" | "slasher" | "slashers" | "jumpscare" | "jumpscares" | "jump scare" | "jump scares" => "horror".into(),
        "romances" | "romantic" | "romcom" | "rom-com" | "love" => "romance".into(),
        "comedies" | "funny" | "silly" => "comedy".into(),
        "documentaries" | "docs" | "doc" => "documentary".into(),
        "sci fi" | "scifi" | "science fiction" => "sci-fi".into(),
        "musicals" => "musical".into(),
        "westerns" => "western".into(),
        "thrillers" => "thriller".into(),
        "dramas" => "drama".into(),
        "mysteries" => "mystery".into(),
        "cartoons" | "animated" => "animation".into(),
        "children" | "childrens" | "kid" => "kids".into(),
        "dubbed" | "dub" => "dub".into(),
        _ => low,
    }
}

fn genre_bit_for_term(term: &str) -> u32 {
    match term {
        "action" => GENRE_ACTION,
        "adventure" => GENRE_ADVENTURE,
        "animation" => GENRE_ANIMATION,
        "comedy" => GENRE_COMEDY,
        "crime" => GENRE_CRIME,
        "documentary" => GENRE_DOCUMENTARY,
        "drama" => GENRE_DRAMA,
        "family" => GENRE_FAMILY,
        "fantasy" => GENRE_FANTASY,
        "history" | "historical" => GENRE_HISTORY,
        "horror" => GENRE_HORROR,
        "music" | "musical" => GENRE_MUSIC,
        "mystery" => GENRE_MYSTERY,
        "romance" => GENRE_ROMANCE,
        "sci-fi" => GENRE_SCIFI,
        "thriller" => GENRE_THRILLER,
        "war" => GENRE_WAR,
        "western" => GENRE_WESTERN,
        "kids" => GENRE_KIDS,
        "reality" => GENRE_REALITY,
        _ => 0,
    }
}

fn is_negation_stopword(w: &str) -> bool {
    matches!(
        w,
        "not" | "no" | "without" | "minus" | "except" | "avoid" | "skip" | "the" | "a" | "an"
            | "and" | "or" | "in" | "on" | "of" | "to" | "for" | "with" | "from" | "too"
            | "very" | "just" | "only" | "under" | "over" | "than" | "any" | "some" | "that"
            | "this" | "is" | "are" | "be"
    )
}

fn push_unique_term(vec: &mut Vec<String>, term: String) {
    if !term.is_empty() && !vec.iter().any(|t| t == &term) {
        vec.push(term);
    }
}

fn parse_hours_or_mins(num_str: &str, unit: &str) -> Option<u16> {
    let val: f32 = num_str.trim().parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let u = unit.trim().to_ascii_lowercase();
    let mins = if u.starts_with('h') {
        (val * 60.0).round()
    } else {
        val.round()
    };
    if !(10.0..=600.0).contains(&mins) {
        return None;
    }
    Some(mins as u16)
}

/// Extract hard filters (media kind, runtime bounds, 4K/HDR/Dolby, EN dub, era/decade,
/// rating floor, and negations) from a free-form natural-language vibe query, leaving
/// clean semantic text for the 256-dim vector + lexical matcher.
pub fn parse_vibe_query(q: &str) -> ParsedVibeQuery {
    let raw = q.trim().to_string();
    let mut parsed = ParsedVibeQuery {
        raw: raw.clone(),
        ..Default::default()
    };
    if raw.is_empty() {
        return parsed;
    }

    let cur_year = chrono::Utc::now().year();
    let mut work = raw.clone();

    // 1. Negations FIRST so "not horror", "no romance", "without comedy", "no anime"
    //    are stripped before positive genre/kind extractors see them.
    let neg_known = re!(
        r"(?i)\b(?:not|no|without|minus|except|avoid|skip)\s+(?:any\s+)?(sci-fi|science\s+fiction|slice\s+of\s+life|rom-?com|jump\s+scares?|body\s+horror|true\s+crime|dark\s+comedy|superhero|documentar(?:y|ies)|animation|horrors?|romances?|romantic|comed(?:y|ies)|action|thrillers?|dramas?|fantasy|anime|westerns?|musicals?|war|kids|family|myster(?:y|ies)|crime|gore|slashers?|scary|dubbed|dub|slow|reality)(?:\s+(?:or|and)\s+(sci-fi|science\s+fiction|horrors?|romances?|romantic|comed(?:y|ies)|action|thrillers?|dramas?|fantasy|anime|westerns?|musicals?|war|kids|family|myster(?:y|ies)|crime|gore))?\b"
    );
    work = neg_known
        .replace_all(&work, |caps: &regex::Captures| {
            if let Some(m1) = caps.get(1) {
                let c = canonical_negation_term(m1.as_str());
                if c == "anime" {
                    parsed.exclude_anime = true;
                }
                push_unique_term(&mut parsed.exclude_terms, c);
            }
            if let Some(m2) = caps.get(2) {
                let c = canonical_negation_term(m2.as_str());
                if c == "anime" {
                    parsed.exclude_anime = true;
                }
                push_unique_term(&mut parsed.exclude_terms, c);
            }
            " "
        })
        .to_string();

    let neg_generic = re!(r"(?i)\b(?:not|no|without|minus|except|avoid|skip)\s+([a-z][a-z0-9-]{1,19}[a-z0-9])\b");
    work = neg_generic
        .replace_all(&work, |caps: &regex::Captures| {
            let w = caps[1].to_ascii_lowercase();
            if is_negation_stopword(&w) {
                caps[0].to_string()
            } else {
                let c = canonical_negation_term(&w);
                if c == "anime" {
                    parsed.exclude_anime = true;
                }
                push_unique_term(&mut parsed.exclude_terms, c);
                " ".to_string()
            }
        })
        .to_string();

    let neg_suffix = re!(r"(?i)\b(horror|romance|comedy|gore|spoiler|anime)-free\b");
    work = neg_suffix
        .replace_all(&work, |caps: &regex::Captures| {
            let c = canonical_negation_term(&caps[1]);
            if c == "anime" {
                parsed.exclude_anime = true;
            }
            push_unique_term(&mut parsed.exclude_terms, c);
            " "
        })
        .to_string();

    // 2. Runtime bounds (explicit numeric expressions first)
    let rt_between = re!(r"(?i)\b(?:between\s+)?(\d+(?:\.\d+)?)\s*(?:-|to|and)\s*(\d+(?:\.\d+)?)\s*(hours?|hrs?|h|minutes?|mins?|m)\b");
    work = rt_between
        .replace_all(&work, |caps: &regex::Captures| {
            if let (Some(lo), Some(hi)) = (
                parse_hours_or_mins(&caps[1], &caps[3]),
                parse_hours_or_mins(&caps[2], &caps[3]),
            ) {
                let (a, b) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                parsed.min_runtime_min = Some(a);
                parsed.max_runtime_min = Some(b);
                " ".to_string()
            } else {
                caps[0].to_string()
            }
        })
        .to_string();

    let rt_under = re!(r"(?i)(?:\b(?:under|below|less\s+than|max|at\s+most|sub-?)\s*|<=?\s*)(\d+(?:\.\d+)?)\s*(hours?|hrs?|h|minutes?|mins?|m)\b");
    work = rt_under
        .replace_all(&work, |caps: &regex::Captures| {
            if let Some(m) = parse_hours_or_mins(&caps[1], &caps[2]) {
                parsed.max_runtime_min = Some(parsed.max_runtime_min.map_or(m, |cur| cur.min(m)));
                " ".to_string()
            } else {
                caps[0].to_string()
            }
        })
        .to_string();

    let rt_over = re!(r"(?i)(?:\b(?:over|above|more\s+than|longer\s+than|at\s+least|min)\s*|>=?\s*)(\d+(?:\.\d+)?)\s*(hours?|hrs?|h|minutes?|mins?|m)\b");
    work = rt_over
        .replace_all(&work, |caps: &regex::Captures| {
            if let Some(m) = parse_hours_or_mins(&caps[1], &caps[2]) {
                parsed.min_runtime_min = Some(parsed.min_runtime_min.map_or(m, |cur| cur.max(m)));
                " ".to_string()
            } else {
                caps[0].to_string()
            }
        })
        .to_string();

    if re!(r"(?i)\b(?:short|quick\s+watch|tight\s+runtime|breezy)\b").is_match(&work) {
        if parsed.max_runtime_min.is_none() {
            parsed.max_runtime_min = Some(100);
        }
        work = re!(r"(?i)\b(?:short|quick\s+watch|tight\s+runtime|breezy)\b")
            .replace_all(&work, " ")
            .to_string();
    }
    if re!(r"(?i)\b(?:epic|sprawling|marathon\s+length|long\s+(?:movie|film))\b").is_match(&work) {
        if parsed.min_runtime_min.is_none() {
            parsed.min_runtime_min = Some(145);
        }
        // Keep "epic" in semantic text so epic-scale concepts still boost, strip only explicit length phrasing
        work = re!(r"(?i)\b(?:marathon\s+length|long\s+(?:movie|film))\b")
            .replace_all(&work, " ")
            .to_string();
    }

    // 3. Quality & language / dub hints
    if re!(r"(?i)\b(?:dolby\s+vision|dovi|dv)\b").is_match(&work) {
        parsed.require_4k = true;
        parsed.require_hdr = true;
        parsed.require_dolby = true;
        work = re!(r"(?i)\b(?:dolby\s+vision|dovi|dv)\b").replace_all(&work, " ").to_string();
    }
    if re!(r"(?i)\b(?:dolby\s+(?:atmos|audio)|dolby|atmos)\b").is_match(&work) {
        parsed.require_dolby = true;
        work = re!(r"(?i)\b(?:dolby\s+(?:atmos|audio)|dolby|atmos)\b").replace_all(&work, " ").to_string();
    }
    if re!(r"(?i)\b(?:hdr10\+|hdr10\b|hdr\b)").is_match(&work) {
        parsed.require_hdr = true;
        work = re!(r"(?i)\b(?:hdr10\+|hdr10\b|hdr\b)").replace_all(&work, " ").to_string();
    }
    if re!(r"(?i)\b(?:4k|uhd|2160p|ultra\s*hd)\b").is_match(&work) {
        parsed.require_4k = true;
        work = re!(r"(?i)\b(?:4k|uhd|2160p|ultra\s*hd)\b").replace_all(&work, " ").to_string();
    }
    if !parsed.exclude_terms.iter().any(|t| t == "dub")
        && re!(r"(?i)(?:\(\s*(?:en|eng|english)\s*dub\s*\)|\b(?:english|eng|en)\s+dub(?:bed)?\b|\bdubbed\b|\(\s*dub\s*\))").is_match(&work)
    {
        parsed.require_dub = true;
        work = re!(r"(?i)(?:\(\s*(?:en|eng|english)\s*dub\s*\)|\b(?:english|eng|en)\s+dub(?:bed)?\b|\bdubbed\b|\(\s*dub\s*\))")
            .replace_all(&work, " ")
            .to_string();
    }

    // 4. Era / decade
    let dec_re = re!(r"(?i)\b(?:from\s+(?:the\s+)?)?(1950s|1960s|1970s|1980s|1990s|2000s|2010s|2020s|50s|60s|70s|80s|90s|00s)\b");
    work = dec_re
        .replace_all(&work, |caps: &regex::Captures| {
            let tok = caps[1].to_ascii_lowercase();
            let start = match tok.as_str() {
                "50s" | "1950s" => 1950,
                "60s" | "1960s" => 1960,
                "70s" | "1970s" => 1970,
                "80s" | "1980s" => 1980,
                "90s" | "1990s" => 1990,
                "00s" | "2000s" => 2000,
                "2010s" => 2010,
                "2020s" => 2020,
                _ => 0,
            };
            if start > 0 {
                parsed.year_min = Some(start);
                parsed.year_max = Some(start + 9);
            }
            " "
        })
        .to_string();

    let yr_after = re!(r"(?i)\b(?:after|since|from)\s+(19[3-9]\d|20[0-3]\d)\b");
    work = yr_after
        .replace_all(&work, |caps: &regex::Captures| {
            if let Ok(y) = caps[1].parse::<i32>() {
                if y <= cur_year + 1 {
                    parsed.year_min = Some(y);
                    return " ".to_string();
                }
            }
            caps[0].to_string()
        })
        .to_string();

    let yr_before = re!(r"(?i)\b(?:before|pre-?)\s*(19[3-9]\d|20[0-3]\d)\b");
    work = yr_before
        .replace_all(&work, |caps: &regex::Captures| {
            if let Ok(y) = caps[1].parse::<i32>() {
                if y <= cur_year + 1 {
                    parsed.year_max = Some(y - 1);
                    return " ".to_string();
                }
            }
            caps[0].to_string()
        })
        .to_string();

    if parsed.year_min.is_none()
        && parsed.year_max.is_none()
        && re!(r"(?i)\b(?:recent|new\s+releases?|modern|brand\s+new)\b").is_match(&work)
    {
        parsed.year_min = Some((cur_year - 4).max(2020));
        work = re!(r"(?i)\b(?:recent|new\s+releases?|brand\s+new)\b")
            .replace_all(&work, " ")
            .to_string();
    }
    if parsed.year_min.is_none()
        && parsed.year_max.is_none()
        && re!(r"(?i)\b(?:classic|classics|old-?school|vintage)\b").is_match(&work)
    {
        parsed.year_max = Some(1999);
        // Keep "classic" out of hard-strip only if needed, strip explicit filter token
        work = re!(r"(?i)\b(?:classics?|old-?school)\b").replace_all(&work, " ").to_string();
    }

    // 5. Rating floor
    let rat_re = re!(r"(?i)\b(?:rated\s+)?([6-9](?:\.\d)?)\s*\+(?:\s*rated\b)?|\b(?:rated|rating)\s*(?:above|over|>=?)\s*([5-9](?:\.\d)?)\b");
    work = rat_re
        .replace_all(&work, |caps: &regex::Captures| {
            let num_s = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()).unwrap_or("");
            if let Ok(v) = num_s.parse::<f32>() {
                if (5.0..=9.9).contains(&v) {
                    parsed.min_rating = Some(parsed.min_rating.map_or(v, |cur| cur.max(v)));
                    return " ".to_string();
                }
            }
            caps[0].to_string()
        })
        .to_string();

    if re!(r"(?i)\b(?:masterpieces?|all-?time\s+greats?|goated)\b").is_match(&work) {
        parsed.min_rating = Some(parsed.min_rating.map_or(8.0, |cur| cur.max(8.0)));
    } else if re!(r"(?i)\b(?:top[\s-]rated|highly[\s-]rated|critically[\s-]acclaimed)\b").is_match(&work) {
        parsed.min_rating = Some(parsed.min_rating.map_or(7.6, |cur| cur.max(7.6)));
        work = re!(r"(?i)\b(?:top[\s-]rated|highly[\s-]rated)\b").replace_all(&work, " ").to_string();
    }

    // 6. Media kind (movie / film vs series / show vs anime)
    let wants_anime = !parsed.exclude_anime && re!(r"(?i)\b(?:anime|animes)\b").is_match(&work);
    let wants_movie = re!(r"(?i)\b(?:movies?|films?|flicks?|cinema|feature\s+film)\b").is_match(&work);
    let wants_series = re!(r"(?i)\b(?:series|tv\s+shows?|shows?|miniseries|mini-?series|docuseries|television)\b").is_match(&work);

    if wants_anime {
        parsed.anime_only = true;
    }
    if wants_movie && !wants_series {
        parsed.kind = Some("movie".into());
    } else if wants_series && !wants_movie {
        parsed.kind = Some("series".into());
    } else if wants_anime {
        parsed.kind = Some("anime".into());
    }

    // Strip generic media-kind scaffold words from semantic text (keep "anime" only as mild signal via flag)
    work = re!(r"(?i)\b(?:movies?|films?|flicks?|tv\s+shows?|shows?|series|miniseries|mini-?series|anime|animes)\b")
        .replace_all(&work, " ")
        .to_string();
    // Clean dangling prepositions left behind by stripped filter clauses (e.g. "in  from the  rated")
    work = re!(r"(?i)\b(?:in|from|the|with|for|of|a|an|rated)\s*$").replace_all(&work, " ").to_string();

    parsed.semantic_text = norm(&work);
    parsed
}

// ---------------------------------------------------------------------------
// 3. Tokenization, Lightweight Stemming, Feature Hashing & Quantization
// ---------------------------------------------------------------------------

fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "a" | "an" | "the" | "and" | "or" | "but" | "in" | "on" | "at" | "to" | "for" | "of"
            | "with" | "by" | "from" | "as" | "is" | "are" | "was" | "were" | "be" | "been"
            | "being" | "it" | "its" | "this" | "that" | "these" | "those" | "he" | "she"
            | "they" | "them" | "their" | "his" | "her" | "him" | "who" | "whom" | "which"
            | "when" | "where" | "while" | "into" | "onto" | "out" | "about" | "after" | "before"
            | "over" | "under" | "between" | "through" | "during" | "has" | "have" | "had"
            | "do" | "does" | "did" | "will" | "would" | "could" | "should" | "can" | "may"
            | "must" | "one" | "two" | "new" | "more" | "most" | "very" | "just" | "some"
            | "something" | "anything" | "want" | "watch" | "looking" | "find" | "give" | "me"
            | "like" | "good" | "great" | "best" | "really" | "please" | "only" | "also"
            | "than" | "then" | "there" | "here" | "all" | "each" | "other" | "own" | "same"
            | "so" | "up" | "down" | "off" | "now" | "such" | "our" | "your" | "you" | "we"
    )
}

fn stem_word(w: &str) -> &str {
    let len = w.len();
    if len <= 4 {
        return w;
    }
    for suf in ["ingly", "ation", "ment", "ness", "ious", "eous", "ible", "able", "ical"] {
        if len > suf.len() + 3 && w.ends_with(suf) {
            return &w[..len - suf.len()];
        }
    }
    for suf in ["ing", "ies", "ied", "ion", "ive", "ous", "ful", "ish", "ist"] {
        if len > suf.len() + 3 && w.ends_with(suf) {
            return &w[..len - suf.len()];
        }
    }
    for suf in ["ed", "es", "ly", "er", "al"] {
        if len > suf.len() + 3 && w.ends_with(suf) {
            return &w[..len - suf.len()];
        }
    }
    if len > 4 && w.ends_with('s') && !w.ends_with("ss") && !w.ends_with("us") {
        return &w[..len - 1];
    }
    w
}

#[inline]
fn fnv1a_64(bytes: &[u8], seed: u64) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325 ^ seed;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
fn hash_feature(sub: &mut [f32; SUBWORD_DIM], bytes: &[u8], weight: f32, ns: u64) {
    let h1 = fnv1a_64(bytes, ns);
    let h2 = fnv1a_64(bytes, ns ^ 0x9e3779b97f4a7c15);
    let idx = (h1 as usize) % SUBWORD_DIM;
    let sign = if (h2 & 1) == 0 { 1.0f32 } else { -1.0f32 };
    sub[idx] += sign * weight;
}

fn hash_text_into_subword(sub: &mut [f32; SUBWORD_DIM], text_norm: &str, weight: f32, add_trigrams: bool) {
    if text_norm.is_empty() || weight == 0.0 {
        return;
    }
    let mut prev_stem: Option<&str> = None;
    let mut bigram_buf = String::with_capacity(40);
    for tok in text_norm.split_whitespace() {
        if tok.len() < 2 || is_stopword(tok) {
            prev_stem = None;
            continue;
        }
        let st = stem_word(tok);
        hash_feature(sub, tok.as_bytes(), weight * 0.65, 0x1111);
        hash_feature(sub, st.as_bytes(), weight, 0x2222);

        if let Some(prev) = prev_stem {
            bigram_buf.clear();
            bigram_buf.push_str(prev);
            bigram_buf.push('_');
            bigram_buf.push_str(st);
            hash_feature(sub, bigram_buf.as_bytes(), weight * 0.7, 0x3333);
        }
        prev_stem = Some(st);

        if add_trigrams && tok.len() >= 4 && tok.is_ascii() {
            let b = tok.as_bytes();
            let tri_w = weight * 0.22;
            for win in b.windows(3) {
                hash_feature(sub, win, tri_w, 0x4444);
            }
        }
    }
}

/// Fast word/phrase check against a lowercase ASCII-normalized haystack (space-padded).
#[inline]
fn contains_term_padded(padded: &str, term: &str) -> bool {
    if padded.len() < term.len() + 2 {
        return false;
    }
    let bytes = padded.as_bytes();
    let tb = term.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = padded[pos..].find(term) {
        let abs = pos + rel;
        let left_ok = abs == 0 || bytes[abs - 1] == b' ';
        let right = abs + tb.len();
        let right_ok = right >= bytes.len() || bytes[right] == b' ';
        if left_ok && right_ok {
            return true;
        }
        pos = abs + 1;
    }
    false
}

fn score_ontology_from_text(
    ont: &mut [f32; ONTOLOGY_DIM],
    padded_norm: &str,
    genre_mask: u32,
    tmdb_kws: &[i64],
    text_scale: f32,
    include_genre_prior: bool,
) {
    for (dim, def) in ONTOLOGY.iter().enumerate() {
        let mut s = 0.0f32;
        for &(term, w) in def.terms {
            // Normalize hyphenated terms on the fly if needed
            if term.contains('-') || term.contains('\'') {
                let tn = norm(term);
                if !tn.is_empty() && contains_term_padded(padded_norm, &tn) {
                    s += w * text_scale;
                }
            } else if contains_term_padded(padded_norm, term) {
                s += w * text_scale;
            }
        }
        if !tmdb_kws.is_empty() && !def.tmdb_kw.is_empty() {
            for &kw in def.tmdb_kw {
                if tmdb_kws.contains(&kw) {
                    s += 1.6 * text_scale;
                }
            }
        }
        if include_genre_prior && def.genre_bits != 0 && (genre_mask & def.genre_bits) != 0 {
            let hits = (genre_mask & def.genre_bits).count_ones() as f32;
            s += 0.35 * hits;
        }
        if s > 0.0 {
            // Concave saturation prevents one repetitive keyword from monopolizing a dimension
            ont[dim] += (1.0 + s).ln() * 1.45;
        }
    }
}

fn l2_normalize(slice: &mut [f32]) -> f32 {
    let mut sum_sq = 0.0f32;
    for &x in slice.iter() {
        sum_sq += x * x;
    }
    let norm_val = sum_sq.sqrt();
    if norm_val > 1e-6 {
        let inv = 1.0 / norm_val;
        for x in slice.iter_mut() {
            *x *= inv;
        }
    }
    norm_val
}

fn combine_and_quantize(
    mut ont: [f32; ONTOLOGY_DIM],
    mut sub: [f32; SUBWORD_DIM],
    ont_weight: f32,
    sub_weight: f32,
) -> [i8; VEC_DIM] {
    let ont_norm = l2_normalize(&mut ont);
    let sub_norm = l2_normalize(&mut sub);

    let (ow, sw) = match (ont_norm > 1e-6, sub_norm > 1e-6) {
        (true, true) => (ont_weight, sub_weight),
        (true, false) => (1.0, 0.0),
        (false, true) => (0.0, 1.0),
        (false, false) => (0.0, 0.0),
    };

    let mut full = [0.0f32; VEC_DIM];
    for i in 0..ONTOLOGY_DIM {
        full[i] = ont[i] * ow;
    }
    for i in 0..SUBWORD_DIM {
        full[ONTOLOGY_DIM + i] = sub[i] * sw;
    }
    l2_normalize(&mut full);

    let mut q = [0i8; VEC_DIM];
    for i in 0..VEC_DIM {
        q[i] = (full[i] * 127.0).round().clamp(-127.0, 127.0) as i8;
    }
    q
}

#[inline(always)]
fn dot_i8_256(a: &[i8; VEC_DIM], b: &[i8; VEC_DIM]) -> i32 {
    let mut acc = 0i32;
    for i in 0..VEC_DIM {
        acc += (a[i] as i32) * (b[i] as i32);
    }
    acc
}

fn vec_to_blob(v: &[i8; VEC_DIM]) -> [u8; VEC_DIM] {
    let mut out = [0u8; VEC_DIM];
    for i in 0..VEC_DIM {
        out[i] = v[i] as u8;
    }
    out
}

fn blob_to_vec(blob: &[u8]) -> Option<[i8; VEC_DIM]> {
    if blob.len() != VEC_DIM {
        return None;
    }
    let mut out = [0i8; VEC_DIM];
    for i in 0..VEC_DIM {
        out[i] = blob[i] as i8;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 4. Document Encoding & Genre Mapping
// ---------------------------------------------------------------------------

fn genres_to_mask(genre_ids: &[i64], text_hint: &str, extra_genre_names: &[String]) -> u32 {
    let mut mask = 0u32;
    for &g in genre_ids {
        mask |= match g {
            28 => GENRE_ACTION,
            12 => GENRE_ADVENTURE,
            16 => GENRE_ANIMATION,
            35 => GENRE_COMEDY,
            80 => GENRE_CRIME,
            99 => GENRE_DOCUMENTARY,
            18 => GENRE_DRAMA,
            10751 => GENRE_FAMILY,
            14 => GENRE_FANTASY,
            36 => GENRE_HISTORY,
            27 => GENRE_HORROR,
            10402 => GENRE_MUSIC,
            9648 => GENRE_MYSTERY,
            10749 => GENRE_ROMANCE,
            878 => GENRE_SCIFI,
            53 => GENRE_THRILLER,
            10752 | 10768 => GENRE_WAR,
            37 => GENRE_WESTERN,
            10762 => GENRE_KIDS,
            10764 | 10766 | 10767 => GENRE_REALITY,
            10759 => GENRE_ACTION | GENRE_ADVENTURE,
            10765 => {
                // Disambiguate TV "Sci-Fi & Fantasy" when text gives clear cues
                let has_sf = text_hint.contains("sci") || text_hint.contains("space")
                    || text_hint.contains("alien") || text_hint.contains("cyber")
                    || text_hint.contains("future") || text_hint.contains("robot")
                    || text_hint.contains("time travel");
                let has_fa = text_hint.contains("magic") || text_hint.contains("dragon")
                    || text_hint.contains("wizard") || text_hint.contains("fantasy")
                    || text_hint.contains("kingdom") || text_hint.contains("demon")
                    || text_hint.contains("witch");
                match (has_sf, has_fa) {
                    (true, false) => GENRE_SCIFI,
                    (false, true) => GENRE_FANTASY,
                    _ => GENRE_SCIFI | GENRE_FANTASY,
                }
            }
            _ => 0,
        };
    }
    for name in extra_genre_names {
        let low = name.trim().to_ascii_lowercase();
        if low.contains("action") { mask |= GENRE_ACTION; }
        if low.contains("adventure") { mask |= GENRE_ADVENTURE; }
        if low.contains("anim") { mask |= GENRE_ANIMATION; }
        if low.contains("comedy") { mask |= GENRE_COMEDY; }
        if low.contains("crime") { mask |= GENRE_CRIME; }
        if low.contains("doc") { mask |= GENRE_DOCUMENTARY; }
        if low.contains("drama") { mask |= GENRE_DRAMA; }
        if low.contains("family") { mask |= GENRE_FAMILY; }
        if low.contains("fantasy") { mask |= GENRE_FANTASY; }
        if low.contains("histor") { mask |= GENRE_HISTORY; }
        if low.contains("horror") { mask |= GENRE_HORROR; }
        if low.contains("music") { mask |= GENRE_MUSIC; }
        if low.contains("mystery") { mask |= GENRE_MYSTERY; }
        if low.contains("romance") { mask |= GENRE_ROMANCE; }
        if low.contains("sci-fi") || low.contains("sci fi") || low.contains("science fiction") { mask |= GENRE_SCIFI; }
        if low.contains("thriller") { mask |= GENRE_THRILLER; }
        if low.contains("war") { mask |= GENRE_WAR; }
        if low.contains("western") { mask |= GENRE_WESTERN; }
        if low.contains("kids") { mask |= GENRE_KIDS; }
        if low.contains("reality") || low.contains("talk") || low.contains("soap") { mask |= GENRE_REALITY; }
    }
    mask
}

/// Input bundle used to build a quantized `VibeDoc` (usable from both live `App` and unit tests).
#[derive(Clone, Debug, Default)]
pub struct VibeDocInput {
    pub kind: char, // 'm' or 's'
    pub id: i64,
    pub tmdb: String,
    pub title: String,
    pub orig_title: String,
    pub year: i32,
    pub runtime_min: u16,
    pub rating: f32,
    pub popularity: f32,
    pub is_4k: bool,
    pub is_hdr: bool,
    pub is_dolby: bool,
    pub has_dub: bool,
    pub is_anime: bool,
    pub cam_only: bool,
    pub high_substance: bool,
    pub prestige_studio: bool,
    pub poster: String,
    pub overview: String,
    pub genre_ids: Vec<i64>,
    pub genre_names: Vec<String>,
    pub tmdb_kw_ids: Vec<i64>,
    pub kw_texts: Vec<String>,
    pub people: Vec<String>,
    pub lens_text: String,
    pub anilist_tags: Vec<(String, i64)>,
    pub anilist_extra: String,
}

#[derive(Clone, Debug)]
struct VibeHot {
    vec: [i8; VEC_DIM],
    flags: u32,
    genre_mask: u32,
    year: i32,
    runtime_min: u16,
    kind: u8, // b'm' or b's'
    rating: f32,
    popularity: f32,
}

#[derive(Clone, Debug)]
struct VibeMeta {
    id: i64,
    tmdb: String,
    title: String,
    title_norm: String,
    poster: String,
    overview: String,
}

/// Public combined document record used for persistence & testing.
#[derive(Clone, Debug)]
pub struct VibeDoc {
    pub kind: u8,
    pub id: i64,
    pub tmdb: String,
    pub title: String,
    pub title_norm: String,
    pub year: i32,
    pub runtime_min: u16,
    pub rating: f32,
    pub popularity: f32,
    pub flags: u32,
    pub genre_mask: u32,
    pub poster: String,
    pub overview: String,
    pub vec: [i8; VEC_DIM],
}

impl VibeDoc {
    fn split(self) -> (VibeHot, VibeMeta) {
        let hot = VibeHot {
            vec: self.vec,
            flags: self.flags,
            genre_mask: self.genre_mask,
            year: self.year,
            runtime_min: self.runtime_min,
            kind: self.kind,
            rating: self.rating,
            popularity: self.popularity,
        };
        let meta = VibeMeta {
            id: self.id,
            tmdb: self.tmdb,
            title: self.title,
            title_norm: self.title_norm,
            poster: self.poster,
            overview: self.overview,
        };
        (hot, meta)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn from_parts(h: &VibeHot, m: &VibeMeta) -> Self {
        Self {
            kind: h.kind,
            id: m.id,
            tmdb: m.tmdb.clone(),
            title: m.title.clone(),
            title_norm: m.title_norm.clone(),
            year: h.year,
            runtime_min: h.runtime_min,
            rating: h.rating,
            popularity: h.popularity,
            flags: h.flags,
            genre_mask: h.genre_mask,
            poster: m.poster.clone(),
            overview: m.overview.clone(),
            vec: h.vec,
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Build a quantized 256-dim `VibeDoc` from normalized title, metadata, Mind Lens, and AniList signals.
pub fn encode_doc(inp: &VibeDocInput) -> VibeDoc {
    let title_norm = norm(&inp.title);
    let orig_norm = norm(&inp.orig_title);
    let overview_norm = norm(&inp.overview);
    let lens_norm = norm(&inp.lens_text);
    let al_extra_norm = norm(&inp.anilist_extra);

    let mut flags = 0u32;
    if inp.is_4k { flags |= FLAG_4K; }
    if inp.is_hdr { flags |= FLAG_HDR; }
    if inp.is_dolby { flags |= FLAG_DOLBY; }
    if inp.has_dub { flags |= FLAG_HAS_DUB; }
    if inp.is_anime { flags |= FLAG_IS_ANIME; }
    if inp.cam_only { flags |= FLAG_CAM_ONLY; }
    if inp.high_substance { flags |= FLAG_HIGH_SUB; }
    if inp.prestige_studio { flags |= FLAG_PRESTIGE; }

    let mut kw_buf = String::new();
    for &kid in &inp.tmdb_kw_ids {
        if let Some(txt) = known_tmdb_keyword(kid) {
            kw_buf.push(' ');
            kw_buf.push_str(txt);
        }
    }
    for kw in &inp.kw_texts {
        kw_buf.push(' ');
        kw_buf.push_str(kw);
    }
    let kw_norm = norm(&kw_buf);

    let mut tag_buf = String::new();
    for (tag, rank) in &inp.anilist_tags {
        if *rank >= 45 {
            tag_buf.push(' ');
            tag_buf.push_str(tag);
        }
    }
    let tag_norm = norm(&tag_buf);

    let genre_text = inp.genre_names.join(" ");
    let genre_norm = norm(&genre_text);

    // Combined text for ontology detection (space-padded for O(1) word boundary matching)
    let mut combined = String::with_capacity(
        title_norm.len() + overview_norm.len() + kw_norm.len() + tag_norm.len() + lens_norm.len() + al_extra_norm.len() + genre_norm.len() + 16
    );
    combined.push(' ');
    for part in [
        title_norm.as_str(),
        orig_norm.as_str(),
        genre_norm.as_str(),
        kw_norm.as_str(),
        tag_norm.as_str(),
        overview_norm.as_str(),
        lens_norm.as_str(),
        al_extra_norm.as_str(),
    ] {
        if !part.is_empty() {
            combined.push_str(part);
            combined.push(' ');
        }
    }

    let genre_mask = genres_to_mask(&inp.genre_ids, &combined, &inp.genre_names);

    // 1. 64-dim Semantic Ontology vector
    let mut ont = [0.0f32; ONTOLOGY_DIM];
    score_ontology_from_text(&mut ont, &combined, genre_mask, &inp.tmdb_kw_ids, 1.0, true);

    // Extra ontology signal from high-substance / prestige studio / anime flags
    if inp.high_substance {
        ont[43] += 0.9; // prestige_auteur
        ont[57] += 0.5; // intimate character study
    }
    if inp.prestige_studio {
        ont[18] += 1.0; // sakuga_hype
        ont[43] += 0.7; // prestige_auteur
    }
    if inp.is_4k && inp.is_hdr {
        ont[44] += 0.45; // visual_spectacle
    }

    // 2. 192-dim Feature-Hashed Word + Bigram + Trigram semantic projection
    let mut sub = [0.0f32; SUBWORD_DIM];
    hash_text_into_subword(&mut sub, &title_norm, 2.2, true);
    if !orig_norm.is_empty() && orig_norm != title_norm {
        hash_text_into_subword(&mut sub, &orig_norm, 1.4, true);
    }
    hash_text_into_subword(&mut sub, &genre_norm, 1.4, false);
    hash_text_into_subword(&mut sub, &kw_norm, 1.6, false);
    hash_text_into_subword(&mut sub, &tag_norm, 1.8, true);
    hash_text_into_subword(&mut sub, &overview_norm, 1.0, true);
    hash_text_into_subword(&mut sub, &lens_norm, 1.2, false);
    hash_text_into_subword(&mut sub, &al_extra_norm, 1.1, false);
    for person in &inp.people {
        let pn = norm(person);
        if !pn.is_empty() {
            hash_text_into_subword(&mut sub, &pn, 1.35, false);
        }
    }

    let vec = combine_and_quantize(ont, sub, 0.72, 0.69);

    VibeDoc {
        kind: if inp.kind == 's' { b's' } else { b'm' },
        id: inp.id,
        tmdb: inp.tmdb.clone(),
        title: inp.title.clone(),
        title_norm,
        year: inp.year,
        runtime_min: inp.runtime_min,
        rating: inp.rating,
        popularity: inp.popularity,
        flags,
        genre_mask,
        poster: inp.poster.clone(),
        overview: truncate_chars(inp.overview.trim(), 260),
        vec,
    }
}

struct EncodedQuery {
    vec: [i8; VEC_DIM],
    active_concepts: Vec<(usize, f32)>,
    exclude_genre_mask: u32,
    semantic_tokens: Vec<String>,
    has_semantic_signal: bool,
}

fn encode_query(parsed: &ParsedVibeQuery) -> EncodedQuery {
    let mut exclude_genre_mask = 0u32;
    let mut neg_ont = [0.0f32; ONTOLOGY_DIM];
    for term in &parsed.exclude_terms {
        exclude_genre_mask |= genre_bit_for_term(term);
        let padded = format!(" {} ", norm(term));
        score_ontology_from_text(&mut neg_ont, &padded, 0, &[], 1.0, false);
    }

    let padded = format!(" {} ", parsed.semantic_text);
    let mut ont = [0.0f32; ONTOLOGY_DIM];
    score_ontology_from_text(&mut ont, &padded, 0, &[], 1.25, false);

    // Subtle concept nudges from non-stripped quality/era cues
    if parsed.anime_only {
        ont[18] += 0.35; // gentle anime craft alignment
    }
    if parsed.min_runtime_min.is_some_and(|m| m >= 145) {
        ont[44] += 0.35; // visual spectacle / epic
    }
    if parsed.year_max.is_some_and(|y| y <= 1999) && parsed.year_min.is_some_and(|y| y >= 1980) {
        ont[56] += 0.4; // retro nostalgia
    }

    // Apply negative push against explicitly excluded mood concepts
    for i in 0..ONTOLOGY_DIM {
        if neg_ont[i] > 0.0 && ont[i] == 0.0 {
            ont[i] = -0.45 * neg_ont[i].min(1.5);
        }
    }

    let mut active_concepts: Vec<(usize, f32)> = ont
        .iter()
        .enumerate()
        .filter(|(_, &v)| v > 0.15)
        .map(|(i, &v)| (i, v))
        .collect();
    active_concepts.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut sub = [0.0f32; SUBWORD_DIM];
    hash_text_into_subword(&mut sub, &parsed.semantic_text, 1.5, true);

    let has_ont = active_concepts.iter().any(|(_, v)| *v > 0.15);
    let has_sub = sub.iter().any(|&v| v.abs() > 1e-6);
    let vec = combine_and_quantize(ont, sub, 0.78, 0.62);

    let semantic_tokens: Vec<String> = parsed
        .semantic_text
        .split_whitespace()
        .filter(|w| w.len() >= 3 && !is_stopword(w))
        .map(|w| stem_word(w).to_string())
        .collect();

    EncodedQuery {
        vec,
        active_concepts,
        exclude_genre_mask,
        semantic_tokens,
        has_semantic_signal: has_ont || has_sub,
    }
}

// ---------------------------------------------------------------------------
// 5. SQLite Persistence (`data/vibe.db`)
// ---------------------------------------------------------------------------

fn open_vibe_db(data_dir: &Path) -> Result<Connection, String> {
    if !data_dir.as_os_str().is_empty() {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("create_dir_all({}): {e}", data_dir.display()))?;
    }
    let db_path = data_dir.join("vibe.db");
    let conn = Connection::open(&db_path)
        .map_err(|e| format!("open({}): {e}", db_path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-16000;
         CREATE TABLE IF NOT EXISTS vibe_meta (
             k TEXT PRIMARY KEY,
             v TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS vibe_vectors (
             doc_key TEXT PRIMARY KEY,
             kind TEXT NOT NULL,
             item_id INTEGER NOT NULL,
             tmdb TEXT NOT NULL,
             title TEXT NOT NULL,
             title_norm TEXT NOT NULL,
             year INTEGER NOT NULL,
             runtime_min INTEGER NOT NULL,
             rating REAL NOT NULL,
             popularity REAL NOT NULL,
             flags INTEGER NOT NULL,
             genre_mask INTEGER NOT NULL,
             poster TEXT NOT NULL,
             overview TEXT NOT NULL,
             vec BLOB NOT NULL
         );",
    )
    .map_err(|e| format!("vibe.db init error: {e}"))?;
    Ok(conn)
}

fn read_meta_val(conn: &Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT v FROM vibe_meta WHERE k = ?1", params![key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
}

// ---------------------------------------------------------------------------
// 6. VibeIndex (Thread-Safe In-Memory Flat Index + SQLite WAL Store)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct VibeState {
    hot: Vec<VibeHot>,
    meta: Vec<VibeMeta>,
    fingerprint: String,
    built_at_ms: i64,
    last_build_ms: u64,
    source: &'static str, // "empty" | "sqlite" | "rebuilt" | "memory"
    movie_count: usize,
    series_count: usize,
    anime_count: usize,
    uhd_count: usize,
    dub_count: usize,
}

impl VibeState {
    fn set_docs(
        &mut self,
        docs: Vec<VibeDoc>,
        fingerprint: String,
        built_at_ms: i64,
        last_build_ms: u64,
        source: &'static str,
    ) {
        let n = docs.len();
        let mut hot = Vec::with_capacity(n);
        let mut meta = Vec::with_capacity(n);
        let mut movie_count = 0usize;
        let mut series_count = 0usize;
        let mut anime_count = 0usize;
        let mut uhd_count = 0usize;
        let mut dub_count = 0usize;

        for d in docs {
            if d.kind == b's' {
                series_count += 1;
            } else {
                movie_count += 1;
            }
            if (d.flags & FLAG_IS_ANIME) != 0 {
                anime_count += 1;
            }
            if (d.flags & FLAG_4K) != 0 {
                uhd_count += 1;
            }
            if (d.flags & FLAG_HAS_DUB) != 0 {
                dub_count += 1;
            }
            let (h, m) = d.split();
            hot.push(h);
            meta.push(m);
        }

        self.hot = hot;
        self.meta = meta;
        self.fingerprint = fingerprint;
        self.built_at_ms = built_at_ms;
        self.last_build_ms = last_build_ms;
        self.source = source;
        self.movie_count = movie_count;
        self.series_count = series_count;
        self.anime_count = anime_count;
        self.uhd_count = uhd_count;
        self.dub_count = dub_count;
    }
}

pub struct VibeIndex {
    data_dir: PathBuf,
    state: RwLock<VibeState>,
    db_lock: Mutex<()>,
    building: AtomicBool,
}

struct BuildGuard<'a>(&'a AtomicBool);
impl Drop for BuildGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl VibeIndex {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            state: RwLock::new(VibeState {
                source: "empty",
                ..Default::default()
            }),
            db_lock: Mutex::new(()),
            building: AtomicBool::new(false),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("vibe.db")
    }

    /// Replace the in-memory index directly from pre-built `VibeDoc`s (used by tests & rebuilds).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn load_docs_in_memory(&self, docs: Vec<VibeDoc>, fingerprint: String) {
        let mut st = self.state.write().unwrap();
        st.set_docs(docs, fingerprint, now_ms(), 0, "memory");
    }

    /// Persist `docs` + `fingerprint` into `data/vibe.db` in a single transaction,
    /// then run `PRAGMA wal_checkpoint(TRUNCATE)` so WAL stays compacted to 0 bytes.
    pub fn save_to_db(
        &self,
        docs: &[VibeDoc],
        fingerprint: &str,
        built_at_ms: i64,
        build_ms: u64,
    ) -> Result<(), String> {
        let _guard = self.db_lock.lock().unwrap();
        let mut conn = open_vibe_db(&self.data_dir)?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("vibe.db tx start error: {e}"))?;
        tx.execute("DELETE FROM vibe_vectors", [])
            .map_err(|e| format!("vibe.db clear error: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO vibe_vectors
                     (doc_key, kind, item_id, tmdb, title, title_norm, year, runtime_min, rating, popularity, flags, genre_mask, poster, overview, vec)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                )
                .map_err(|e| format!("vibe.db prepare error: {e}"))?;
            for d in docs {
                let kind_s = if d.kind == b's' { "s" } else { "m" };
                let doc_key = format!("{kind_s}:{}", d.id);
                let blob = vec_to_blob(&d.vec);
                stmt.execute(params![
                    doc_key,
                    kind_s,
                    d.id,
                    d.tmdb,
                    d.title,
                    d.title_norm,
                    d.year,
                    d.runtime_min as i64,
                    d.rating as f64,
                    d.popularity as f64,
                    d.flags as i64,
                    d.genre_mask as i64,
                    d.poster,
                    d.overview,
                    &blob[..],
                ])
                .map_err(|e| format!("vibe.db insert error: {e}"))?;
            }
        }
        tx.execute(
            "INSERT INTO vibe_meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params!["schema_version", SCHEMA_VERSION],
        )
        .map_err(|e| format!("vibe.db meta error: {e}"))?;
        tx.execute(
            "INSERT INTO vibe_meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params!["fingerprint", fingerprint],
        )
        .map_err(|e| format!("vibe.db meta error: {e}"))?;
        tx.execute(
            "INSERT INTO vibe_meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params!["built_at_ms", built_at_ms.to_string()],
        )
        .map_err(|e| format!("vibe.db meta error: {e}"))?;
        tx.execute(
            "INSERT INTO vibe_meta (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params!["last_build_ms", build_ms.to_string()],
        )
        .map_err(|e| format!("vibe.db meta error: {e}"))?;
        tx.commit()
            .map_err(|e| format!("vibe.db commit error: {e}"))?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|e| format!("vibe.db wal_checkpoint error: {e}"))?;
        Ok(())
    }

    /// Load the quantized vector index from `data/vibe.db` into memory if schema matches
    /// (and optionally require an exact catalog `expected_fingerprint`).
    pub fn load_from_db(&self, expected_fingerprint: Option<&str>) -> Result<usize, String> {
        let _guard = self.db_lock.lock().unwrap();
        let db_path = self.db_path();
        if !db_path.exists() {
            return Err("vibe.db does not exist".into());
        }
        let conn = open_vibe_db(&self.data_dir)?;
        let schema = read_meta_val(&conn, "schema_version").unwrap_or_default();
        if schema != SCHEMA_VERSION {
            return Err(format!("schema mismatch: found '{schema}', expected '{SCHEMA_VERSION}'"));
        }
        let fp = read_meta_val(&conn, "fingerprint").unwrap_or_default();
        if let Some(want) = expected_fingerprint {
            if fp != want {
                return Err("catalog fingerprint changed".into());
            }
        }
        let built_at_ms = read_meta_val(&conn, "built_at_ms")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let last_build_ms = read_meta_val(&conn, "last_build_ms")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        let mut stmt = conn
            .prepare(
                "SELECT kind, item_id, tmdb, title, title_norm, year, runtime_min, rating, popularity, flags, genre_mask, poster, overview, vec
                 FROM vibe_vectors",
            )
            .map_err(|e| format!("vibe.db query error: {e}"))?;

        let mut docs = Vec::new();
        let rows = stmt
            .query_map([], |r| {
                let kind_s: String = r.get(0)?;
                let id: i64 = r.get(1)?;
                let tmdb: String = r.get(2)?;
                let title: String = r.get(3)?;
                let title_norm: String = r.get(4)?;
                let year: i32 = r.get(5)?;
                let runtime_min: i64 = r.get(6)?;
                let rating: f64 = r.get(7)?;
                let popularity: f64 = r.get(8)?;
                let flags: i64 = r.get(9)?;
                let genre_mask: i64 = r.get(10)?;
                let poster: String = r.get(11)?;
                let overview: String = r.get(12)?;
                let blob: Vec<u8> = r.get(13)?;
                Ok((
                    kind_s, id, tmdb, title, title_norm, year, runtime_min, rating, popularity,
                    flags, genre_mask, poster, overview, blob,
                ))
            })
            .map_err(|e| format!("vibe.db row map error: {e}"))?;

        for row in rows {
            let Ok((
                kind_s, id, tmdb, title, title_norm, year, runtime_min, rating, popularity, flags,
                genre_mask, poster, overview, blob,
            )) = row
            else {
                continue;
            };
            let Some(vec) = blob_to_vec(&blob) else { continue };
            docs.push(VibeDoc {
                kind: if kind_s == "s" { b's' } else { b'm' },
                id,
                tmdb,
                title,
                title_norm,
                year,
                runtime_min: runtime_min.clamp(0, u16::MAX as i64) as u16,
                rating: rating as f32,
                popularity: popularity as f32,
                flags: flags as u32,
                genre_mask: genre_mask as u32,
                poster,
                overview,
                vec,
            });
        }

        let count = docs.len();
        let mut st = self.state.write().unwrap();
        st.set_docs(docs, fp, built_at_ms, last_build_ms, "sqlite");
        Ok(count)
    }

    /// Export a snapshot of all loaded `VibeDoc`s (used for diagnostics and tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn snapshot_docs(&self) -> Vec<VibeDoc> {
        let st = self.state.read().unwrap();
        st.hot
            .iter()
            .zip(st.meta.iter())
            .map(|(h, m)| VibeDoc::from_parts(h, m))
            .collect()
    }

    fn catalog_fingerprint(app: &App) -> String {
        let cat = app.catalog();
        let meta_len = app.meta.read().unwrap().len();
        let lens_stats = app.lens.stats();
        let lens_n = lens_stats["analyzedCount"].as_u64().unwrap_or(0);
        let al_n = lens_stats["anilistEnrichedCount"].as_u64().unwrap_or(0);
        let (dub_yes, _, dub_total) = app.dubs.counts();
        format!(
            "v{SCHEMA_VERSION}:{}:{}:{}:{}:{}:{}:{}:{}",
            cat.loaded_at,
            cat.en_movies.len(),
            cat.en_series.len(),
            meta_len,
            lens_n,
            al_n,
            dub_yes,
            dub_total
        )
    }

    /// Load cleanly from `vibe.db` if the catalog fingerprint matches; otherwise rebuild & persist.
    pub fn load_or_build(&self, app: &App) -> Value {
        if !app.ready() {
            return self.stats();
        }
        let fp = Self::catalog_fingerprint(app);
        {
            let st = self.state.read().unwrap();
            if !st.hot.is_empty() && st.fingerprint == fp {
                return self.stats();
            }
        }
        let t0 = Instant::now();
        if let Ok(n) = self.load_from_db(Some(&fp)) {
            if n > 0 {
                println!("[vibe] loaded {n} vectors from vibe.db in {}ms", t0.elapsed().as_millis());
                return self.stats();
            }
        }
        self.rebuild_from_app(app)
    }

    /// Rebuild the entire semantic vector index from `App`'s English movies & series,
    /// TMDB `Meta`, Mind Lens cache, AniList cache, and verified English Dub cache,
    /// then persist to `data/vibe.db` with `PRAGMA wal_checkpoint(TRUNCATE)`.
    pub fn rebuild_from_app(&self, app: &App) -> Value {
        if self.building.swap(true, Ordering::SeqCst) {
            return self.stats();
        }
        let _guard = BuildGuard(&self.building);
        let t0 = Instant::now();
        let cat = app.catalog();
        let fp = Self::catalog_fingerprint(app);

        // Single-lock snapshots of auxiliary caches to avoid per-item contention
        let kw_id_to_name: HashMap<i64, String> = {
            let g = app.kw_cache.lock().unwrap();
            let mut m = HashMap::new();
            for (name, id_opt) in g.iter() {
                if let Some(id) = id_opt {
                    m.insert(*id, name.clone());
                }
            }
            m
        };

        let (dub_movie_yes, dub_series_yes): (HashSet<i64>, HashSet<i64>) = {
            let snap = app.dubs.snapshot();
            let mut dm = HashSet::new();
            let mut ds = HashSet::new();
            for (k, entry) in snap {
                if !entry.has_en {
                    continue;
                }
                if let Some(mid) = k.strip_prefix("m:").and_then(|x| x.parse::<i64>().ok()) {
                    dm.insert(mid);
                }
                if let Some(sid) = entry.sid.filter(|&s| s > 0) {
                    ds.insert(sid);
                }
            }
            (dm, ds)
        };

        let lens_stats = app.lens.stats();
        let has_any_lens = lens_stats["analyzedCount"].as_u64().unwrap_or(0) > 0;
        let has_any_al = lens_stats["anilistEnrichedCount"].as_u64().unwrap_or(0) > 0;

        let mut docs: Vec<VibeDoc> = Vec::with_capacity(cat.en_movies.len() + cat.en_series.len());

        {
            let meta_db = app.meta.read().unwrap();
            let build_one = |it: &Item, is_series: bool| -> VibeDoc {
                let mt = if is_series { "tv" } else { "movie" };
                let m: Option<&Meta> = it
                    .tmdb
                    .as_deref()
                    .and_then(|t| meta_db.get(&format!("{mt}:{t}")))
                    .filter(|m| !m.missing);

                let cam_only = it.cam && it.variants.iter().all(|v| v.cam);
                let is_4k = (!it.cam && it.uhd) || it.variants.iter().any(|v| !v.cam && v.uhd);
                let is_hdr = (!it.cam && (it.hdr || it.dv))
                    || it.variants.iter().any(|v| !v.cam && (v.hdr || v.dv));
                let is_dolby = (!it.cam && (it.dv || it.dolby_audio))
                    || it.variants.iter().any(|v| !v.cam && (v.dv || v.dolby_audio));
                let is_anime = crate::anime::is_anime_item_with(&cat, &meta_db, it);

                let has_dub = if is_series {
                    dub_series_yes.contains(&it.id)
                        || it.variants.iter().any(|v| !v.sub_market && dub_series_yes.contains(&v.id))
                } else {
                    dub_movie_yes.contains(&it.id)
                        || it.variants.iter().any(|v| !v.sub_market && dub_movie_yes.contains(&v.id))
                };

                let poster = if let Some(mm) = m.filter(|mm| !mm.pp.is_empty()) {
                    tmdb_img(&mm.pp, "w342")
                } else {
                    it.poster.replace("/t/p/w600_and_h900_bestv2/", "/t/p/w342/")
                };

                let year = m
                    .map(|mm| mm.year())
                    .filter(|&y| y > 0)
                    .or(it.year)
                    .unwrap_or(0);
                let runtime_min = m.map(|mm| mm.rt.clamp(0, 600) as u16).unwrap_or(0);
                let rating = m
                    .filter(|mm| mm.va > 0.0)
                    .map(|mm| ((mm.va * 10.0).round() / 10.0) as f32)
                    .unwrap_or(it.rating as f32);
                let popularity = m.map(|mm| mm.p as f32).unwrap_or(0.0);

                let overview = m
                    .filter(|mm| !mm.ov.is_empty())
                    .map(|mm| mm.ov.clone())
                    .unwrap_or_else(|| it.plot.clone());

                let mut genre_ids: Vec<i64> = Vec::new();
                let mut genre_names: Vec<String> = Vec::new();
                if let Some(mm) = m {
                    genre_ids.extend_from_slice(&mm.g);
                    for &gid in &mm.g {
                        if let Some(gn) = genre_name(is_series, gid) {
                            genre_names.push(gn.to_string());
                        }
                    }
                }
                if genre_names.is_empty() && !it.genre.is_empty() {
                    for part in it.genre.split([',', '/', '|']) {
                        let p = part.trim();
                        if !p.is_empty() {
                            genre_names.push(p.to_string());
                        }
                    }
                }

                let mut tmdb_kw_ids = Vec::new();
                let mut kw_texts = Vec::new();
                let mut people = Vec::new();
                let mut orig_title = String::new();
                if let Some(mm) = m {
                    tmdb_kw_ids.extend_from_slice(&mm.kw);
                    for &kid in &mm.kw {
                        if let Some(name) = kw_id_to_name.get(&kid) {
                            kw_texts.push(name.clone());
                        }
                    }
                    people.extend(mm.dir.iter().cloned());
                    people.extend(mm.cast.iter().cloned());
                    orig_title = mm.ot.clone();
                }

                let mut high_substance = false;
                let mut lens_text = String::new();
                if has_any_lens {
                    if let Some(lens) = app.lens.cached_lens(&format!("{}:{}", it.k, it.id)) {
                        if lens["substanceScore"].as_i64().unwrap_or(0) >= 70 {
                            high_substance = true;
                        }
                        if let Some(v) = lens["verdict"].as_str() {
                            lens_text.push_str(v);
                            lens_text.push(' ');
                        }
                        if let Some(arr) = lens["humanNatureValue"].as_array() {
                            for ins in arr {
                                if let Some(s) = ins.as_str() {
                                    lens_text.push_str(s);
                                    lens_text.push(' ');
                                }
                            }
                        }
                        if let Some(arr) = lens["framingSignals"].as_array() {
                            for sig in arr {
                                if let Some(lbl) = sig["label"].as_str() {
                                    lens_text.push_str(lbl);
                                    lens_text.push(' ');
                                }
                            }
                        }
                    }
                }

                let mut prestige_studio = false;
                let mut anilist_tags: Vec<(String, i64)> = Vec::new();
                let mut anilist_extra = String::new();
                if is_anime && has_any_al {
                    if let Some(al) = app.lens.cached_anilist(&it.title) {
                        prestige_studio = al["prestigeStudio"].as_bool().unwrap_or(false);
                        if let Some(st) = al["studio"].as_str() {
                            anilist_extra.push_str(st);
                            anilist_extra.push(' ');
                        }
                        if let Some(dem) = al["demographic"].as_str() {
                            anilist_extra.push_str(dem);
                            anilist_extra.push(' ');
                        }
                        if let Some(desc) = al["description"].as_str() {
                            anilist_extra.push_str(&truncate_chars(desc, 360));
                            anilist_extra.push(' ');
                        }
                        if let Some(gs) = al["genres"].as_array() {
                            for g in gs {
                                if let Some(gs_str) = g.as_str() {
                                    genre_names.push(gs_str.to_string());
                                }
                            }
                        }
                        if let Some(tags) = al["tags"].as_array() {
                            for t in tags {
                                if let Some(name) = t["name"].as_str() {
                                    let rank = t["rank"].as_i64().unwrap_or(50);
                                    anilist_tags.push((name.to_string(), rank));
                                }
                            }
                        }
                    }
                }

                encode_doc(&VibeDocInput {
                    kind: if is_series { 's' } else { 'm' },
                    id: it.id,
                    tmdb: it.tmdb.clone().unwrap_or_default(),
                    title: it.title.clone(),
                    orig_title,
                    year,
                    runtime_min,
                    rating,
                    popularity,
                    is_4k,
                    is_hdr,
                    is_dolby,
                    has_dub,
                    is_anime,
                    cam_only,
                    high_substance,
                    prestige_studio,
                    poster,
                    overview,
                    genre_ids,
                    genre_names,
                    tmdb_kw_ids,
                    kw_texts,
                    people,
                    lens_text,
                    anilist_tags,
                    anilist_extra,
                })
            };

            for it in cat.en_movie_items() {
                if it.sport {
                    continue;
                }
                docs.push(build_one(it, false));
            }
            for it in cat.en_series_items() {
                if it.sport {
                    continue;
                }
                docs.push(build_one(it, true));
            }
        }

        let built_at = now_ms();
        let build_ms = t0.elapsed().as_millis() as u64;
        if let Err(e) = self.save_to_db(&docs, &fp, built_at, build_ms) {
            eprintln!("[vibe] failed to persist vibe.db: {e}");
        }
        let indexed = docs.len();
        {
            let mut st = self.state.write().unwrap();
            st.set_docs(docs, fp, built_at, build_ms, "rebuilt");
        }
        println!("[vibe] indexed {indexed} items into 256-dim i8 vectors + vibe.db in {build_ms}ms");
        self.stats()
    }

    /// Execute a sub-15ms semantic vibe search against the currently loaded in-memory index.
    pub fn search_loaded(&self, query: &str, limit: usize, hide_cams: bool) -> Value {
        let t0 = Instant::now();
        let limit = limit.clamp(1, 100);
        let parsed = parse_vibe_query(query);
        let st = self.state.read().unwrap();
        let indexed_count = st.hot.len();

        if parsed.raw.is_empty() || indexed_count == 0 {
            return json!({
                "query": parsed.raw,
                "parsed": parsed,
                "elapsedMs": (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
                "indexedCount": indexed_count,
                "results": [],
            });
        }

        let eq = encode_query(&parsed);
        let want_kind_byte: Option<u8> = match parsed.kind.as_deref() {
            Some("movie") => Some(b'm'),
            Some("series") => Some(b's'),
            _ => None,
        };
        let req_flags: u32 = (if parsed.require_4k { FLAG_4K } else { 0 })
            | (if parsed.require_hdr { FLAG_HDR } else { 0 })
            | (if parsed.require_dolby { FLAG_DOLBY } else { 0 })
            | (if parsed.require_dub { FLAG_HAS_DUB } else { 0 })
            | (if parsed.anime_only { FLAG_IS_ANIME } else { 0 });

        let forbid_flags: u32 = (if hide_cams { FLAG_CAM_ONLY } else { 0 })
            | (if parsed.exclude_anime { FLAG_IS_ANIME } else { 0 });

        // Phase 1: Cache-friendly, branch-light linear scan over contiguous `VibeHot`
        let shortlist_cap = (limit * 4).clamp(48, 256);
        let mut shortlist: Vec<(f32, f32, usize)> = Vec::with_capacity(shortlist_cap + 1);
        let mut min_in_shortlist = f32::NEG_INFINITY;

        for (ix, h) in st.hot.iter().enumerate() {
            if let Some(kb) = want_kind_byte {
                if h.kind != kb {
                    continue;
                }
            }
            if (h.flags & req_flags) != req_flags {
                continue;
            }
            if (h.flags & forbid_flags) != 0 {
                continue;
            }
            if (h.genre_mask & eq.exclude_genre_mask) != 0 {
                continue;
            }
            if let Some(max_rt) = parsed.max_runtime_min {
                if h.runtime_min == 0 || h.runtime_min > max_rt {
                    continue;
                }
            }
            if let Some(min_rt) = parsed.min_runtime_min {
                if h.runtime_min < min_rt {
                    continue;
                }
            }
            if let Some(ymin) = parsed.year_min {
                if h.year < ymin {
                    continue;
                }
            }
            if let Some(ymax) = parsed.year_max {
                if h.year == 0 || h.year > ymax {
                    continue;
                }
            }
            if let Some(min_r) = parsed.min_rating {
                if h.rating < min_r {
                    continue;
                }
            }

            let cos = if eq.has_semantic_signal {
                dot_i8_256(&eq.vec, &h.vec) as f32 / 16129.0
            } else {
                0.5
            };

            // Gentle quality prior so real acclaimed items win ties without overriding semantics
            let rat_prior = (h.rating.clamp(0.0, 10.0) / 10.0) * 0.065;
            let pop_prior = ((1.0 + h.popularity.max(0.0)).ln() / 6.0).min(1.0) * 0.035;
            let prelim = cos + rat_prior + pop_prior;

            if shortlist.len() < shortlist_cap {
                shortlist.push((prelim, cos, ix));
                if shortlist.len() == shortlist_cap {
                    shortlist.sort_by(|a, b| b.0.total_cmp(&a.0));
                    min_in_shortlist = shortlist.last().map(|x| x.0).unwrap_or(f32::NEG_INFINITY);
                }
            } else if prelim > min_in_shortlist {
                shortlist.pop();
                shortlist.push((prelim, cos, ix));
                shortlist.sort_by(|a, b| b.0.total_cmp(&a.0));
                min_in_shortlist = shortlist.last().map(|x| x.0).unwrap_or(f32::NEG_INFINITY);
            }
        }

        // Phase 2: Refine only the small shortlist with exact lexical & explanation signals
        let mut ranked: Vec<(f32, f32, usize, Vec<String>)> = Vec::with_capacity(shortlist.len());
        let q_sem = &parsed.semantic_text;

        for (prelim, cos, ix) in shortlist {
            let h = &st.hot[ix];
            let m = &st.meta[ix];

            // Extra check: if excluded terms aren't standard genres, ensure they don't dominate title/overview
            if !parsed.exclude_terms.is_empty() {
                let ov_low = m.overview.to_ascii_lowercase();
                let mut excluded_hit = false;
                for t in &parsed.exclude_terms {
                    if genre_bit_for_term(t) == 0 && t != "anime" && t != "dub" {
                        if m.title_norm.contains(t.as_str()) || ov_low.contains(t.as_str()) {
                            excluded_hit = true;
                            break;
                        }
                    }
                }
                if excluded_hit {
                    continue;
                }
            }

            let mut score = prelim;
            let mut title_exact_hit = false;
            let mut lexical_hits = 0usize;

            if !q_sem.is_empty() {
                if m.title_norm == *q_sem {
                    score += 0.45;
                    title_exact_hit = true;
                } else if m.title_norm.contains(q_sem.as_str()) {
                    score += 0.24;
                    title_exact_hit = true;
                } else if !eq.semantic_tokens.is_empty() {
                    let ov_norm = norm(&m.overview);
                    for tok in &eq.semantic_tokens {
                        if m.title_norm.contains(tok.as_str()) {
                            lexical_hits += 2;
                        } else if ov_norm.contains(tok.as_str()) {
                            lexical_hits += 1;
                        }
                    }
                    if lexical_hits > 0 {
                        let ratio = (lexical_hits as f32 / (eq.semantic_tokens.len() as f32 * 1.5)).min(1.0);
                        score += ratio * 0.16;
                    }
                }
            }

            // Build explainable reasons (up to 4 crisp pills)
            let mut reasons: Vec<String> = Vec::with_capacity(4);

            // Top overlapping semantic ontology dimensions
            let mut concept_overlaps: Vec<(f32, usize)> = eq
                .active_concepts
                .iter()
                .filter_map(|&(dim, qw)| {
                    let dv = h.vec[dim] as f32 / 127.0;
                    if dv > 0.08 {
                        Some((qw * dv, dim))
                    } else {
                        None
                    }
                })
                .collect();
            concept_overlaps.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, dim) in concept_overlaps.into_iter().take(2) {
                reasons.push(ONTOLOGY[dim].label.to_string());
            }

            if title_exact_hit && reasons.len() < 4 {
                reasons.push("Title match".into());
            }
            if let Some(max_rt) = parsed.max_runtime_min {
                if h.runtime_min > 0 && h.runtime_min <= max_rt && reasons.len() < 4 {
                    reasons.push(format!("{}m runtime", h.runtime_min));
                }
            } else if let Some(min_rt) = parsed.min_runtime_min {
                if h.runtime_min >= min_rt && reasons.len() < 4 {
                    reasons.push(format!("Epic {}m", h.runtime_min));
                }
            }
            if parsed.require_dub && (h.flags & FLAG_HAS_DUB) != 0 && reasons.len() < 4 {
                reasons.push("EN Dub".into());
            }
            if (parsed.require_4k || parsed.require_hdr) && (h.flags & FLAG_4K) != 0 && reasons.len() < 4 {
                reasons.push(if (h.flags & FLAG_HDR) != 0 { "4K HDR".into() } else { "4K UHD".into() });
            }
            if parsed.require_dolby && (h.flags & FLAG_DOLBY) != 0 && reasons.len() < 4 {
                reasons.push("Dolby".into());
            }
            if (h.flags & FLAG_HIGH_SUB) != 0 && reasons.len() < 4 {
                reasons.push("High substance".into());
            }
            if (h.flags & FLAG_PRESTIGE) != 0 && reasons.len() < 4 {
                reasons.push("Prestige studio".into());
            }
            if reasons.is_empty() {
                if h.rating >= 7.8 {
                    reasons.push(format!("Rated {:.1}", h.rating));
                } else {
                    reasons.push("Semantic match".into());
                }
            }

            ranked.push((score, cos, ix, reasons));
        }

        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        ranked.truncate(limit);

        // Calibrate matchPct (45..=99) smoothly from semantic cosine + lexical alignment
        let results: Vec<Value> = ranked
            .into_iter()
            .map(|(score, cos, ix, reasons)| {
                let h = &st.hot[ix];
                let m = &st.meta[ix];
                let kind_s = if h.kind == b's' { "s" } else { "m" };
                let is_4k = (h.flags & FLAG_4K) != 0;
                let has_dub = (h.flags & FLAG_HAS_DUB) != 0;
                let is_anime = (h.flags & FLAG_IS_ANIME) != 0;
                let pct_f = if eq.has_semantic_signal {
                    (50.0 + (cos.clamp(0.0, 1.0) * 44.0) + ((score - cos).clamp(0.0, 0.35) * 18.0))
                        .round()
                        .clamp(15.0, 99.0)
                } else {
                    (68.0 + (h.rating.clamp(0.0, 10.0) * 3.0)).round().clamp(50.0, 98.0)
                };
                json!({
                    "kind": kind_s,
                    "k": kind_s,
                    "id": m.id,
                    "tmdb": if m.tmdb.is_empty() { Value::Null } else { json!(m.tmdb) },
                    "title": m.title,
                    "year": if h.year > 0 { json!(h.year) } else { Value::Null },
                    "poster": m.poster,
                    "rating": (h.rating as f64 * 10.0).round() / 10.0,
                    "score": (score as f64 * 1000.0).round() / 1000.0,
                    "matchPct": pct_f as u8,
                    "runtimeMin": h.runtime_min,
                    "is4k": is_4k,
                    "uhd": is_4k,
                    "hasDub": has_dub,
                    "isAnime": is_anime,
                    "reasons": reasons,
                    "overview": m.overview,
                })
            })
            .collect();

        let elapsed_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
        json!({
            "query": parsed.raw,
            "parsed": parsed,
            "elapsedMs": elapsed_ms,
            "indexedCount": indexed_count,
            "results": results,
        })
    }

    /// Search using `App` (auto-loads from `vibe.db` or builds once on first call if not yet ready).
    pub fn search(&self, app: &App, query: &str, limit: usize) -> Value {
        let is_empty = self.state.read().unwrap().hot.is_empty();
        if is_empty && app.ready() {
            let _ = self.load_or_build(app);
        }
        let hide_cams = crate::discover::hide_cams_enabled(app);
        self.search_loaded(query, limit, hide_cams)
    }

    /// Return diagnostic and coverage stats for the vibe search index.
    pub fn stats(&self) -> Value {
        let st = self.state.read().unwrap();
        let db_bytes = std::fs::metadata(self.db_path()).map(|m| m.len()).unwrap_or(0);
        json!({
            "ready": !st.hot.is_empty(),
            "building": self.building.load(Ordering::Relaxed),
            "indexedCount": st.hot.len(),
            "movieCount": st.movie_count,
            "seriesCount": st.series_count,
            "animeCount": st.anime_count,
            "uhdCount": st.uhd_count,
            "dubCount": st.dub_count,
            "dimensions": VEC_DIM,
            "ontologyDims": ONTOLOGY_DIM,
            "subwordDims": SUBWORD_DIM,
            "builtAtMs": st.built_at_ms,
            "lastBuildMs": st.last_build_ms,
            "dbFile": "vibe.db",
            "dbBytes": db_bytes,
            "fingerprint": st.fingerprint,
            "source": st.source,
        })
    }

    /// Spawn the non-blocking background loader/indexer for a specific `Arc<VibeIndex>`.
    pub fn spawn_background_indexer_for(index: Arc<Self>, app: Arc<App>) {
        tokio::spawn(async move {
            // Wait until the catalog finishes loading (never blocks server startup)
            for _ in 0..240 {
                if app.ready() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            if !app.ready() {
                return;
            }

            // 1. Instant warm-load from vibe.db (even if slightly stale) so Vibe Search is
            //    immediately ready without competing with startup page prewarming.
            let idx_c = index.clone();
            let app_c = app.clone();
            let needs_refresh = tokio::task::spawn_blocking(move || {
                let fp = Self::catalog_fingerprint(&app_c);
                let t0 = Instant::now();
                if let Ok(n) = idx_c.load_from_db(None) {
                    if n > 0 {
                        let st_fp = idx_c.state.read().unwrap().fingerprint.clone();
                        let fresh = st_fp == fp;
                        println!(
                            "[vibe] loaded {n} vectors from vibe.db in {}ms ({})",
                            t0.elapsed().as_millis(),
                            if fresh { "fresh" } else { "warm; refresh deferred" }
                        );
                        return !fresh;
                    }
                }
                true
            })
            .await
            .unwrap_or(true);

            // 2. Defer any full vector rebuild until startup prewarm settles and playback is idle.
            if needs_refresh || app.meta_running.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_secs(10)).await;
                if app.meta_running.load(Ordering::Relaxed) {
                    for _ in 0..600 {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        if !app.meta_running.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                }
                while app.stream.is_active() || app.is_shell_playing() {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                let idx_r = index.clone();
                let app_r = app.clone();
                let _ = tokio::task::spawn_blocking(move || idx_r.load_or_build(&app_r)).await;
            }
        });
    }
}

// ---------------------------------------------------------------------------
// 7. Global Facade (works both standalone and when attached to `App`)
// ---------------------------------------------------------------------------

static GLOBAL_VIBE: OnceLock<Arc<VibeIndex>> = OnceLock::new();

/// Register an existing `Arc<VibeIndex>` (e.g. from `App`) as the shared global instance.
#[allow(dead_code)]
pub fn init_global(index: Arc<VibeIndex>) {
    let _ = GLOBAL_VIBE.set(index);
}

/// Return the shared global `Arc<VibeIndex>`, initializing it at `data_dir` if needed.
#[allow(dead_code)]
pub fn global_index(data_dir: &Path) -> Arc<VibeIndex> {
    GLOBAL_VIBE
        .get_or_init(|| Arc::new(VibeIndex::new(data_dir.to_path_buf())))
        .clone()
}

#[allow(dead_code)]
pub fn rebuild_from_app(app: &App) -> Value {
    global_index(&app.data).rebuild_from_app(app)
}

#[allow(dead_code)]
pub fn search(app: &App, query: &str, limit: usize) -> Value {
    global_index(&app.data).search(app, query, limit)
}

#[allow(dead_code)]
pub fn stats(app: &App) -> Value {
    global_index(&app.data).stats()
}

#[allow(dead_code)]
pub fn spawn_background_indexer(app: Arc<App>) {
    let idx = global_index(&app.data);
    VibeIndex::spawn_background_indexer_for(idx, app);
}

// ---------------------------------------------------------------------------
// 8. Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tv_vibe_test_{tag}_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_vibe_query_extracts_runtime_quality_dub_decade_and_negations() {
        let p1 = parse_vibe_query(
            "Rainy neo-noir movie under 2 hours in 4K HDR from the 90s rated 8+ not horror no romance without comedy",
        );
        assert_eq!(p1.kind.as_deref(), Some("movie"));
        assert!(!p1.anime_only);
        assert_eq!(p1.max_runtime_min, Some(120));
        assert_eq!(p1.min_runtime_min, None);
        assert!(p1.require_4k);
        assert!(p1.require_hdr);
        assert_eq!(p1.year_min, Some(1990));
        assert_eq!(p1.year_max, Some(1999));
        assert_eq!(p1.min_rating, Some(8.0));
        assert!(p1.exclude_terms.contains(&"horror".to_string()));
        assert!(p1.exclude_terms.contains(&"romance".to_string()));
        assert!(p1.exclude_terms.contains(&"comedy".to_string()));
        assert!(p1.semantic_text.contains("rainy"));
        assert!(p1.semantic_text.contains("noir"));
        assert!(!p1.semantic_text.contains("horror"));
        assert!(!p1.semantic_text.contains("romance"));
        assert!(!p1.semantic_text.contains("comedy"));

        let p2 = parse_vibe_query("Hype tournament anime (EN dub) from 2010s");
        assert_eq!(p2.kind.as_deref(), Some("anime"));
        assert!(p2.anime_only);
        assert!(p2.require_dub);
        assert_eq!(p2.year_min, Some(2010));
        assert_eq!(p2.year_max, Some(2019));
        assert!(p2.semantic_text.contains("tournament"));
        assert!(p2.semantic_text.contains("hype"));

        let p3 = parse_vibe_query("short cozy slice of life series under 90 min");
        assert_eq!(p3.kind.as_deref(), Some("series"));
        assert_eq!(p3.max_runtime_min, Some(90), "explicit 90 min overrides short=100");

        let p4 = parse_vibe_query("epic classic masterpiece dolby sci-fi film");
        assert_eq!(p4.kind.as_deref(), Some("movie"));
        assert_eq!(p4.min_runtime_min, Some(145));
        assert_eq!(p4.year_max, Some(1999));
        assert_eq!(p4.min_rating, Some(8.0));
        assert!(p4.require_dolby);

        let p5 = parse_vibe_query("short indie drama");
        assert_eq!(p5.max_runtime_min, Some(100));
    }

    #[test]
    fn semantic_vectors_rank_neo_noir_and_tournament_anime_accurately() {
        let dir = temp_dir("semantic_rank");
        let idx = VibeIndex::new(dir.clone());

        let docs = vec![
            encode_doc(&VibeDocInput {
                kind: 'm',
                id: 101,
                tmdb: "101".into(),
                title: "Neon Rain".into(),
                year: 1995,
                runtime_min: 108,
                rating: 8.3,
                popularity: 65.0,
                is_4k: true,
                is_hdr: true,
                genre_ids: vec![80, 9648, 878],
                genre_names: vec!["Crime".into(), "Mystery".into(), "Sci-Fi".into()],
                overview: "A cynical detective hunts rogue androids through rain-slicked midnight neon streets in a brooding neo-noir metropolis.".into(),
                ..Default::default()
            }),
            encode_doc(&VibeDocInput {
                kind: 'm',
                id: 102,
                tmdb: "102".into(),
                title: "Three Hour Rainy Noir".into(),
                year: 1997,
                runtime_min: 175,
                rating: 8.6,
                popularity: 70.0,
                is_4k: true,
                genre_ids: vec![80, 9648],
                genre_names: vec!["Crime".into(), "Mystery".into()],
                overview: "A rain-soaked neo-noir detective investigation spanning three hours.".into(),
                ..Default::default()
            }),
            encode_doc(&VibeDocInput {
                kind: 'm',
                id: 103,
                tmdb: "103".into(),
                title: "Cabin Slasher in the Rain".into(),
                year: 1996,
                runtime_min: 94,
                rating: 7.4,
                popularity: 50.0,
                is_4k: true,
                genre_ids: vec![27, 53],
                genre_names: vec!["Horror".into(), "Thriller".into()],
                overview: "A masked killer stalks campers during a rainy midnight storm.".into(),
                ..Default::default()
            }),
            encode_doc(&VibeDocInput {
                kind: 'm',
                id: 104,
                tmdb: "104".into(),
                title: "Sunny Beach Romance".into(),
                year: 2022,
                runtime_min: 96,
                rating: 7.9,
                popularity: 80.0,
                is_4k: true,
                genre_ids: vec![10749, 35],
                genre_names: vec!["Romance".into(), "Comedy".into()],
                overview: "Two college sweethearts fall in love at a cheerful summer resort.".into(),
                ..Default::default()
            }),
            encode_doc(&VibeDocInput {
                kind: 's',
                id: 201,
                tmdb: "201".into(),
                title: "Iron Fist Grand Prix".into(),
                year: 2018,
                runtime_min: 24,
                rating: 8.6,
                popularity: 92.0,
                is_anime: true,
                has_dub: true,
                prestige_studio: true,
                genre_ids: vec![16, 10759],
                genre_names: vec!["Animation".into(), "Action & Adventure".into()],
                anilist_tags: vec![
                    ("Tournament".into(), 95),
                    ("Martial Arts".into(), 92),
                    ("Shounen".into(), 88),
                ],
                anilist_extra: "MAPPA Shounen".into(),
                overview: "Young fighters enter a high-stakes martial arts tournament bracket with hype sakuga arena duels and fierce rivalries.".into(),
                ..Default::default()
            }),
            encode_doc(&VibeDocInput {
                kind: 's',
                id: 202,
                tmdb: "202".into(),
                title: "Sub Only Arena".into(),
                year: 2019,
                runtime_min: 24,
                rating: 8.8,
                popularity: 85.0,
                is_anime: true,
                has_dub: false,
                genre_ids: vec![16, 10759],
                genre_names: vec!["Animation".into(), "Action & Adventure".into()],
                anilist_tags: vec![("Tournament".into(), 95)],
                overview: "A martial arts tournament arena with fierce battles.".into(),
                ..Default::default()
            }),
            encode_doc(&VibeDocInput {
                kind: 's',
                id: 203,
                tmdb: "203".into(),
                title: "Cozy Countryside Bakery".into(),
                year: 2021,
                runtime_min: 24,
                rating: 8.4,
                popularity: 75.0,
                is_anime: true,
                has_dub: true,
                genre_ids: vec![16, 35],
                genre_names: vec!["Animation".into(), "Comedy".into()],
                anilist_tags: vec![("Iyashikei".into(), 94), ("Slice of Life".into(), 96)],
                overview: "Gentle wholesome daily life running a warm relaxing countryside tea cafe and bakery.".into(),
                ..Default::default()
            }),
        ];
        idx.load_docs_in_memory(docs, "test-fp".into());

        // Query 1: Rainy neo-noir under 2h, excluding horror -> Neon Rain must be #1;
        // Three Hour Rainy Noir (>120m) and Cabin Slasher (Horror) must be excluded.
        let r1 = idx.search_loaded("rainy neo-noir movie under 2 hours not horror", 10, true);
        let arr1 = r1["results"].as_array().expect("results array");
        assert!(!arr1.is_empty());
        assert_eq!(arr1[0]["id"].as_i64(), Some(101), "Neon Rain should rank #1");
        assert!(arr1.iter().all(|x| x["id"].as_i64() != Some(102)), "175m movie must be filtered out");
        assert!(arr1.iter().all(|x| x["id"].as_i64() != Some(103)), "horror movie must be filtered out");
        let reasons1: Vec<String> = arr1[0]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        assert!(
            reasons1.iter().any(|r| r.contains("Neo-noir") || r.contains("Rainy")),
            "expected explainable noir/rainy reason pill, got {:?}",
            reasons1
        );

        // Query 2: Hype tournament anime (EN dub) -> Iron Fist Grand Prix must be #1;
        // Sub Only Arena (has_dub=false) must be excluded; Cozy Bakery ranks below.
        let r2 = idx.search_loaded("hype tournament anime (EN dub)", 10, true);
        let arr2 = r2["results"].as_array().expect("results array");
        assert!(!arr2.is_empty());
        assert_eq!(arr2[0]["id"].as_i64(), Some(201), "Iron Fist Grand Prix should rank #1");
        assert!(arr2.iter().all(|x| x["id"].as_i64() != Some(202)), "non-dub anime must be filtered out");
        assert!(arr2.iter().all(|x| x["isAnime"].as_bool() == Some(true)));

        // Query 3: Cozy relaxing anime -> Cozy Countryside Bakery must be #1
        let r3 = idx.search_loaded("cozy relaxing slice of life anime", 10, true);
        let arr3 = r3["results"].as_array().expect("results array");
        assert_eq!(arr3[0]["id"].as_i64(), Some(203), "Cozy Countryside Bakery should rank #1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_persistence_roundtrips_quantized_vectors_and_checkpoints_wal() {
        let dir = temp_dir("sqlite_roundtrip");
        let idx1 = VibeIndex::new(dir.clone());

        let docs: Vec<VibeDoc> = (0..40)
            .map(|i| {
                encode_doc(&VibeDocInput {
                    kind: if i % 2 == 0 { 'm' } else { 's' },
                    id: 5000 + i,
                    tmdb: format!("{}", 9000 + i),
                    title: format!("Cyberpunk Nocturne {i}"),
                    year: 1990 + (i as i32 % 35),
                    runtime_min: 95 + (i as u16 % 40),
                    rating: 7.2 + ((i % 20) as f32) * 0.1,
                    popularity: 40.0 + i as f32,
                    is_4k: i % 3 == 0,
                    is_hdr: i % 6 == 0,
                    is_dolby: i % 4 == 0,
                    has_dub: i % 2 == 1,
                    is_anime: i % 5 == 0,
                    poster: format!("https://image.tmdb.org/t/p/w342/p{i}.jpg"),
                    genre_ids: vec![878, 9648],
                    genre_names: vec!["Sci-Fi".into(), "Mystery".into()],
                    overview: format!(
                        "A mind-bending rainy neo-noir investigation in neon sector {i} with an unreliable narrator."
                    ),
                    ..Default::default()
                })
            })
            .collect();

        let fp = "v1:test-fingerprint:40";
        idx1.save_to_db(&docs, fp, 1_700_000_000_000, 12)
            .expect("save_to_db succeeds");

        assert!(dir.join("vibe.db").exists(), "vibe.db must exist");
        let wal_len = std::fs::metadata(dir.join("vibe.db-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert_eq!(wal_len, 0, "vibe.db-wal must be truncated to 0 bytes after checkpoint");

        let idx2 = VibeIndex::new(dir.clone());
        assert!(
            idx2.load_from_db(Some("wrong-fp")).is_err(),
            "mismatched fingerprint must reject stale db"
        );
        let loaded = idx2
            .load_from_db(Some(fp))
            .expect("load_from_db with matching fingerprint succeeds");
        assert_eq!(loaded, docs.len());

        let mut rt_docs = idx2.snapshot_docs();
        rt_docs.sort_by_key(|d| d.id);
        for (orig, got) in docs.iter().zip(rt_docs.iter()) {
            assert_eq!(orig.id, got.id);
            assert_eq!(orig.kind, got.kind);
            assert_eq!(orig.tmdb, got.tmdb);
            assert_eq!(orig.title, got.title);
            assert_eq!(orig.year, got.year);
            assert_eq!(orig.runtime_min, got.runtime_min);
            assert_eq!(orig.flags, got.flags);
            assert_eq!(orig.genre_mask, got.genre_mask);
            assert_eq!(orig.vec, got.vec, "256-dim i8 vector must roundtrip bit-for-bit");
        }

        let stats = idx2.stats();
        assert_eq!(stats["ready"].as_bool(), Some(true));
        assert_eq!(stats["indexedCount"].as_u64(), Some(40));
        assert_eq!(stats["source"].as_str(), Some("sqlite"));

        let res = idx2.search_loaded("mind-bending neo-noir 4k", 5, true);
        assert_eq!(res["indexedCount"].as_u64(), Some(40));
        assert!(!res["results"].as_array().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
