fn main() {
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
    let default_dir = std::path::PathBuf::from(home).join("Audiobooks");
    audiobook_player::run_desktop_gui(default_dir, std::path::PathBuf::from("."));
}
