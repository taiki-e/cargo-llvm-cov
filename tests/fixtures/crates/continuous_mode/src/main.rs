use std::io::{self, Write as _};

fn main() {
    println!("ready");
    io::stdout().flush().unwrap();
    if io::stdin().read_line(&mut String::new()).unwrap() != 0 {
        println!("received input");
    }
}
