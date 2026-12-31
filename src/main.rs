fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("scrudb {}", scrudb::version());
        return;
    }
    println!("scrudb {}", scrudb::version());
}
