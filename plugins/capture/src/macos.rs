//! Text recognition through Apple's Vision framework: on the device, part of
//! macOS, nothing to install.

use std::ffi::CString;

use vynkor_mac_native::objc2::rc::{autoreleasepool, Retained};
use vynkor_mac_native::objc2::runtime::{AnyObject, Bool};
use vynkor_mac_native::objc2::{class, msg_send, sel};

use crate::error::CaptureError;

#[link(name = "Vision", kind = "framework")]
extern "C" {}
#[link(name = "Foundation", kind = "framework")]
extern "C" {}

type Object = Retained<AnyObject>;

/// Vision's language tags for the codes `tesseract` uses, which is what
/// callers send on every system. `None` for a language it cannot read.
pub fn vision_language(code: &str) -> Option<&'static str> {
    Some(match code {
        "eng" | "en" => "en-US",
        "rus" | "ru" => "ru-RU",
        "ukr" | "uk" => "uk-UA",
        "deu" | "de" => "de-DE",
        "fra" | "fr" => "fr-FR",
        "spa" | "es" => "es-ES",
        "ita" | "it" => "it-IT",
        "por" | "pt" => "pt-BR",
        "chi_sim" => "zh-Hans",
        "chi_tra" => "zh-Hant",
        "jpn" | "ja" => "ja-JP",
        "kor" | "ko" => "ko-KR",
        "ara" | "ar" => "ar-SA",
        "tha" | "th" => "th-TH",
        "vie" | "vi" => "vi-VT",
        _ => return None,
    })
}

/// `rus+eng` to Vision tags; `None` asks Vision to detect the language.
pub fn languages(lang: Option<&str>) -> Result<Vec<&'static str>, CaptureError> {
    lang.into_iter()
        .flat_map(|l| l.split('+'))
        .map(|code| {
            vision_language(code).ok_or_else(|| {
                CaptureError::BadParams(format!("macOS cannot recognize the language '{code}'"))
            })
        })
        .collect()
}

fn string(s: &str) -> Result<Object, CaptureError> {
    let c = CString::new(s).map_err(|_| CaptureError::BadParams("NUL in a string".into()))?;
    // SAFETY: `c` is a NUL-terminated UTF-8 string that outlives the call.
    let made: Option<Object> =
        unsafe { msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()] };
    made.ok_or_else(|| CaptureError::Backend("could not make a string".into()))
}

fn text_of(s: &AnyObject) -> String {
    // SAFETY: `s` is an NSString; the buffer lives as long as it does.
    unsafe {
        let c: *const std::ffi::c_char = msg_send![s, UTF8String];
        if c.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(c).to_string_lossy().into_owned()
        }
    }
}

/// Recognize the text of an image file. Blocks for up to a few seconds.
pub fn recognize(path: &str, languages: &[&str]) -> Result<String, CaptureError> {
    if !std::path::Path::new(path).is_file() {
        return Err(CaptureError::BadParams(format!("no such file: {path}")));
    }
    // SAFETY: documented Foundation and Vision calls with matching types;
    // every object is retained while it is used.
    autoreleasepool(|_| unsafe {
        let url: Object = msg_send![class!(NSURL), fileURLWithPath: &*string(path)?];
        let options: Object = msg_send![class!(NSDictionary), dictionary];
        let handler: Option<Object> = {
            let new: *mut AnyObject = msg_send![class!(VNImageRequestHandler), alloc];
            let raw: *mut AnyObject = msg_send![new, initWithURL: &*url, options: &*options];
            Retained::from_raw(raw)
        };
        let handler =
            handler.ok_or_else(|| CaptureError::Backend("Vision did not start".into()))?;
        let request: Object = msg_send![class!(VNRecognizeTextRequest), new];
        let _: () = msg_send![&*request, setUsesLanguageCorrection: Bool::YES];
        if languages.is_empty() {
            // macOS 13 and later
            let detects: Bool = msg_send![
                &*request,
                respondsToSelector: sel!(setAutomaticallyDetectsLanguage:)
            ];
            if detects.as_bool() {
                let _: () = msg_send![&*request, setAutomaticallyDetectsLanguage: Bool::YES];
            }
        } else {
            let list: Object = msg_send![class!(NSMutableArray), array];
            for l in languages {
                let _: () = msg_send![&*list, addObject: &*string(l)?];
            }
            let _: () = msg_send![&*request, setRecognitionLanguages: &*list];
        }
        let requests: Object = msg_send![class!(NSArray), arrayWithObject: &*request];
        let mut error: *mut AnyObject = std::ptr::null_mut();
        let ok: Bool = msg_send![&*handler, performRequests: &*requests, error: &mut error];
        if !ok.as_bool() {
            let why = if error.is_null() {
                "unknown error".to_string()
            } else {
                let text: Object = msg_send![error, localizedDescription];
                text_of(&text)
            };
            return Err(CaptureError::Backend(format!("Vision: {why}")));
        }
        let results: Option<Object> = msg_send![&*request, results];
        let Some(results) = results else {
            return Ok(String::new());
        };
        let count: usize = msg_send![&*results, count];
        let mut lines = Vec::with_capacity(count);
        for i in 0..count {
            let found: Object = msg_send![&*results, objectAtIndex: i];
            let best: Object = msg_send![&*found, topCandidates: 1usize];
            let best: Option<Object> = msg_send![&*best, firstObject];
            if let Some(best) = best {
                let text: Object = msg_send![&*best, string];
                lines.push(text_of(&text));
            }
        }
        Ok(lines.join("\n"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tesseract_codes_are_understood() {
        assert_eq!(languages(None).unwrap(), Vec::<&str>::new());
        assert_eq!(languages(Some("rus+eng")).unwrap(), ["ru-RU", "en-US"]);
        assert!(languages(Some("lat")).is_err());
    }

    #[test]
    fn a_missing_file_is_named() {
        let e = recognize("/nonexistent.png", &[]).unwrap_err().to_string();
        assert!(e.contains("/nonexistent.png"), "{e}");
    }
}
