//! Saved passwords: generic passwords in the login keychain, typed at a
//! password prompt once the user confirms it's them (Touch ID or their
//! login password; `app` asks once a run). Names and the prompt each was
//! last typed at are read freely; a password itself only when it's about
//! to be typed.
//!
//! Nothing here is reachable from the control socket, MCP or AppleScript:
//! programs in panes can use those, and must not get the passwords.

use crate::ffi::*;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The service the items are saved under, shown as "Where" in Keychain Access.
const SERVICE: &str = "Mightty saved password";

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecClass: CFTypeRef;
    static kSecClassGenericPassword: CFTypeRef;
    static kSecAttrService: CFTypeRef;
    static kSecAttrAccount: CFTypeRef;
    static kSecAttrLabel: CFTypeRef;
    static kSecAttrComment: CFTypeRef;
    static kSecValueData: CFTypeRef;
    static kSecReturnData: CFTypeRef;
    static kSecReturnAttributes: CFTypeRef;
    static kSecMatchLimit: CFTypeRef;
    static kSecMatchLimitAll: CFTypeRef;
    fn SecItemAdd(attributes: CFTypeRef, result: *mut CFTypeRef) -> i32;
    fn SecItemCopyMatching(query: CFTypeRef, result: *mut CFTypeRef) -> i32;
    fn SecItemUpdate(query: CFTypeRef, attributes: CFTypeRef) -> i32;
    fn SecItemDelete(query: CFTypeRef) -> i32;
    fn SecCopyErrorMessageString(status: i32, reserved: *mut c_void) -> CFStringRef;
}

#[link(name = "LocalAuthentication", kind = "framework")]
unsafe extern "C" {
    /// Linked for, so `LAContext` is there to look up.
    static LAErrorDomain: Id;
}

const ERR_DUPLICATE: i32 = -25299;
const ERR_NOT_FOUND: i32 = -25300;

/// A Security framework error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(i32);

impl Error {
    pub fn is_duplicate(self) -> bool {
        self.0 == ERR_DUPLICATE
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        // SAFETY: returns a CFString we own, or null.
        let text = unsafe {
            let message = SecCopyErrorMessageString(self.0, std::ptr::null_mut());
            if message.is_null() {
                String::new()
            } else {
                let text = string_from_ns(message as Id);
                CFRelease(message);
                text
            }
        };
        if text.is_empty() {
            write!(f, "Keychain error {}", self.0)
        } else {
            write!(f, "{text}")
        }
    }
}

fn check(status: i32) -> Result<(), Error> {
    if status == 0 {
        Ok(())
    } else {
        Err(Error(status))
    }
}

/// A saved password's name and the prompt it was last typed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub name: String,
    pub prompt: String,
}

/// A password read for typing. Our copy is wiped when dropped; those the
/// frameworks and the pane's writer make on the way aren't ours to wipe.
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Overwrites `bytes` with zeros, in a way the compiler keeps.
pub fn wipe(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: a valid, exclusive reference.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// A dictionary for a Security call: the service's generic passwords,
/// with `pairs` added. Autoreleased.
///
/// # Safety
/// Main thread or inside an autorelease pool; the values are live objects.
unsafe fn query(service: &str, pairs: &[(CFTypeRef, Id)]) -> Id {
    // SAFETY: as the caller promises; documented signatures.
    unsafe {
        let dict: Id = msg!(class(c"NSMutableDictionary"), c"dictionary");
        let set = |key: CFTypeRef, value: Id| call!(dict, c"setObject:forKey:", value, key as Id);
        set(kSecClass, kSecClassGenericPassword as Id);
        set(kSecAttrService, nsstring(service));
        for &(key, value) in pairs {
            set(key, value);
        }
        dict
    }
}

/// An autoreleased `NSData` copy of `bytes`.
///
/// # Safety
/// Main thread or inside an autorelease pool.
unsafe fn data(bytes: &[u8]) -> Id {
    // SAFETY: as the caller promises; the bytes are copied.
    unsafe {
        msg!(
            class(c"NSData"),
            c"dataWithBytes:length:",
            bytes.as_ptr(),
            bytes.len()
        )
    }
}

fn yes() -> Id {
    // SAFETY: a static constant.
    unsafe { kCFBooleanTrue as Id }
}

/// The saved passwords, by name.
pub fn list() -> Result<Vec<Saved>, Error> {
    list_in(SERVICE)
}

fn list_in(service: &str) -> Result<Vec<Saved>, Error> {
    // SAFETY: documented signatures; the result is an array we own.
    unsafe {
        let pool: Id = new_object(c"NSAutoreleasePool");
        let q = query(
            service,
            &[
                (kSecReturnAttributes, yes()),
                (kSecMatchLimit, kSecMatchLimitAll as Id),
            ],
        );
        let mut result: CFTypeRef = std::ptr::null();
        let status = SecItemCopyMatching(q as CFTypeRef, &mut result);
        let mut saved = Vec::new();
        if status == 0 && !result.is_null() {
            let items = result as Id;
            let count: usize = msg!(items, c"count");
            for i in 0..count {
                let item: Id = msg!(items, c"objectAtIndex:", i);
                let text = |key: CFTypeRef| -> String {
                    let value: Id = msg!(item, c"objectForKey:", key as Id);
                    let is_string: Bool = if value.is_null() {
                        NO
                    } else {
                        msg!(value, c"isKindOfClass:", class(c"NSString"))
                    };
                    if is_string == NO {
                        String::new()
                    } else {
                        string_from_ns(value)
                    }
                };
                saved.push(Saved {
                    name: text(kSecAttrAccount),
                    prompt: text(kSecAttrComment),
                });
            }
            CFRelease(result);
        }
        call!(pool, c"drain");
        match status {
            0 | ERR_NOT_FOUND => {
                saved.sort_by_key(|s| s.name.to_lowercase());
                Ok(saved)
            }
            _ => Err(Error(status)),
        }
    }
}

/// Saves `secret` as `name`; fails as a duplicate if the name is taken.
pub fn add(name: &str, secret: &[u8]) -> Result<(), Error> {
    add_in(SERVICE, name, secret)
}

fn add_in(service: &str, name: &str, secret: &[u8]) -> Result<(), Error> {
    // SAFETY: documented signatures.
    unsafe {
        let pool: Id = new_object(c"NSAutoreleasePool");
        let q = query(
            service,
            &[
                (kSecAttrAccount, nsstring(name)),
                (kSecAttrLabel, nsstring(name)),
                (kSecValueData, data(secret)),
            ],
        );
        let status = SecItemAdd(q as CFTypeRef, std::ptr::null_mut());
        call!(pool, c"drain");
        check(status)
    }
}

/// The password saved as `name`. macOS may ask the user to allow it,
/// when this build isn't the one that saved it.
pub fn secret(name: &str) -> Result<Secret, Error> {
    secret_in(SERVICE, name)
}

fn secret_in(service: &str, name: &str) -> Result<Secret, Error> {
    // SAFETY: documented signatures; the result is data we own.
    unsafe {
        let pool: Id = new_object(c"NSAutoreleasePool");
        let q = query(
            service,
            &[(kSecAttrAccount, nsstring(name)), (kSecReturnData, yes())],
        );
        let mut result: CFTypeRef = std::ptr::null();
        let status = SecItemCopyMatching(q as CFTypeRef, &mut result);
        call!(pool, c"drain");
        check(status)?;
        if result.is_null() {
            return Err(Error(ERR_NOT_FOUND));
        }
        let length: usize = msg!(result as Id, c"length");
        let bytes: *const u8 = msg!(result as Id, c"bytes");
        let secret = Secret(std::slice::from_raw_parts(bytes, length).to_vec());
        CFRelease(result);
        Ok(secret)
    }
}

/// Notes the prompt `name` was just typed at, to offer it first there.
pub fn remember(name: &str, prompt: &str) -> Result<(), Error> {
    remember_in(SERVICE, name, prompt)
}

fn remember_in(service: &str, name: &str, prompt: &str) -> Result<(), Error> {
    // SAFETY: documented signatures.
    unsafe {
        let pool: Id = new_object(c"NSAutoreleasePool");
        let q = query(service, &[(kSecAttrAccount, nsstring(name))]);
        let change: Id = msg!(class(c"NSMutableDictionary"), c"dictionary");
        call!(
            change,
            c"setObject:forKey:",
            nsstring(prompt),
            kSecAttrComment as Id
        );
        let status = SecItemUpdate(q as CFTypeRef, change as CFTypeRef);
        call!(pool, c"drain");
        check(status)
    }
}

/// Deletes the password saved as `name`.
pub fn delete(name: &str) -> Result<(), Error> {
    delete_in(SERVICE, name)
}

fn delete_in(service: &str, name: &str) -> Result<(), Error> {
    // SAFETY: documented signatures.
    unsafe {
        let pool: Id = new_object(c"NSAutoreleasePool");
        let q = query(service, &[(kSecAttrAccount, nsstring(name))]);
        let status = SecItemDelete(q as CFTypeRef);
        call!(pool, c"drain");
        check(status)
    }
}

/// Names in the order to offer them at `prompt`: those last typed at the
/// same prompt first, the rest as they come.
pub fn order(saved: &mut [Saved], prompt: &str) {
    let prompt = prompt.trim();
    saved.sort_by_key(|s| prompt.is_empty() || s.prompt.trim() != prompt);
}

/// The text before the cursor on its row, as the prompt to match saved
/// passwords against: spaces collapsed, at most 200 characters.
pub fn prompt_text(line: &str) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    words.join(" ").chars().take(200).collect()
}

/// A confirmation waiting for its answer: the `LAContext` asking
/// (retained, as an address) and what to do with the answer.
type Confirming = (usize, fn(bool));

static CONFIRMING: Mutex<Option<Confirming>> = Mutex::new(None);
static CONFIRMED: AtomicBool = AtomicBool::new(false);

/// Asks the user to confirm it's them, with Touch ID or their login
/// password, then calls `done` on the main thread with whether they did.
/// macOS shows "Mightty is trying to `reason`". Returns false, without
/// asking, while another confirmation is waiting.
pub fn confirm(reason: &str, done: fn(bool)) -> bool {
    unsafe extern "C" fn replied(_: *const Block, success: Bool, _error: Id) {
        CONFIRMED.store(success != NO, Ordering::SeqCst);
        run_on_main(finish);
    }
    extern "C" fn finish(_: *mut c_void) {
        let Some((context, done)) = CONFIRMING.lock().unwrap().take() else {
            return;
        };
        // SAFETY: main thread; retained by `confirm`.
        unsafe { call!(context as Id, c"release") };
        done(CONFIRMED.load(Ordering::SeqCst));
    }
    static REPLY: Block = Block::with_flag(replied);
    /// Touch ID, or the login password where there's none or it fails.
    const DEVICE_OWNER: isize = 2;

    let mut confirming = CONFIRMING.lock().unwrap();
    if confirming.is_some() {
        return false;
    }
    // SAFETY: main thread; documented signatures. The context stays
    // retained until `finish` has the answer.
    unsafe {
        let _ = &raw const LAErrorDomain;
        let context: Id = new_object(c"LAContext");
        if context.is_null() {
            return false;
        }
        *confirming = Some((context as usize, done));
        drop(confirming);
        // The dialog comes from a system agent, which macOS brings to the
        // front only if we, being there, let it; otherwise its password
        // field has no focus until clicked.
        let ns_app: Id = msg!(class(c"NSApplication"), c"sharedApplication");
        let yield_to = sel(c"yieldActivationToApplicationWithBundleIdentifier:");
        let can_yield: Bool = msg!(ns_app, c"respondsToSelector:", yield_to);
        if can_yield != NO {
            call!(
                ns_app,
                c"yieldActivationToApplicationWithBundleIdentifier:",
                nsstring("com.apple.LocalAuthentication.UIAgent")
            );
        }
        call!(
            context,
            c"evaluatePolicy:localizedReason:reply:",
            DEVICE_OWNER,
            nsstring(reason),
            &REPLY
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(name: &str, prompt: &str) -> Saved {
        Saved {
            name: name.into(),
            prompt: prompt.into(),
        }
    }

    #[test]
    fn last_used_here_comes_first() {
        let mut list = vec![
            saved("db01", "Password:"),
            saved("laptop", "[sudo] password for vu:"),
            saved("signing key", ""),
        ];
        order(&mut list, "[sudo] password for vu:");
        let names: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["laptop", "db01", "signing key"]);
        // No prompt text: the order stays as it was.
        order(&mut list, "");
        let names: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["laptop", "db01", "signing key"]);
    }

    #[test]
    fn prompt_text_is_tidied() {
        assert_eq!(
            prompt_text("  [sudo]  password for vu:   "),
            "[sudo] password for vu:"
        );
        assert_eq!(prompt_text(&"x".repeat(300)).len(), 200);
        assert_eq!(prompt_text(""), "");
    }

    /// Adds, reads, notes, lists and deletes an item in the login
    /// keychain, under a service of its own, and cleans up after. Ignored
    /// by default, as it uses the keychain of whoever runs it:
    /// `cargo test -p mightty-macos keychain -- --ignored`.
    #[test]
    #[ignore]
    fn keychain_round_trip() {
        let service = "Mightty test saved password";
        let _ = delete_in(service, "test");
        add_in(service, "test", b"hunter2").unwrap();
        assert!(
            add_in(service, "test", b"other")
                .unwrap_err()
                .is_duplicate()
        );
        assert_eq!(secret_in(service, "test").unwrap().bytes(), b"hunter2");
        remember_in(service, "test", "Password:").unwrap();
        assert_eq!(list_in(service).unwrap(), [saved("test", "Password:")]);
        delete_in(service, "test").unwrap();
        assert!(list_in(service).unwrap().is_empty());
        assert_eq!(delete_in(service, "test"), Err(Error(ERR_NOT_FOUND)));
    }
}
