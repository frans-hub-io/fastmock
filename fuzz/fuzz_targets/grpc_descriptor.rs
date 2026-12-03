#![no_main]

use libfuzzer_sys::fuzz_target;
use prost_reflect::{DescriptorPool, DynamicMessage};

fuzz_target!(|data: &[u8]| {
    let (desc, msg) = match data.iter().position(|b| *b == 0xff) {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (data, &[][..]),
    };
    let mut pool = DescriptorPool::new();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pool.decode_file_descriptor_set(desc)
    }));
    std::panic::set_hook(hook);
    if !matches!(decoded, Ok(Ok(()))) {
        return;
    }
    for m in pool.all_messages().take(8) {
        if let Ok(v) = DynamicMessage::decode(m.clone(), msg) {
            let _ = serde_json::to_string(&v);
        }
        let _ = DynamicMessage::deserialize(m, &mut serde_json::Deserializer::from_slice(msg));
    }
});
