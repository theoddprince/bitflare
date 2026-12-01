//! Draws the episode menu as a PNG: `cargo run -p bc-video --example menu_preview -- <episodes> <out.png> [title]`.

fn main() {
    let mut args = std::env::args().skip(1);
    let n: usize = args.next().and_then(|a| a.parse().ok()).expect("usage: menu_preview <episodes> <out.png> [title]");
    let out = args.next().expect("usage: menu_preview <episodes> <out.png> [title]");
    let title = args.next().unwrap_or_else(|| "Sword Art Online".into());
    let eps: Vec<String> = (1..=n).map(|i| format!("Episode {i}")).collect();
    bc_video::menu::preview(&title, &eps, 0).save_png(out).expect("save png");
}
