use std::io::Read as _;
use std::process::Child;

/// The `state` of the sign-in address that the command prints, and its output up to that line.
/// A callback without it is not the sign-in's.
pub fn sign_in_state(child: &mut Child) -> (String, String) {
    let stdout = child.stdout.as_mut().unwrap();
    let mut printed = Vec::new();
    loop {
        let mut byte = [0];
        assert_eq!(stdout.read(&mut byte).unwrap(), 1, "no sign-in address was printed");
        printed.push(byte[0]);
        let text = String::from_utf8_lossy(&printed);
        if byte[0] == b'\n'
            && let Some((_, rest)) = text.split_once("state=")
        {
            let state = rest.split(['&', '\n']).next().unwrap().to_owned();
            return (state, text.into_owned());
        }
    }
}
