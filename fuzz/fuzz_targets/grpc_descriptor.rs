#![no_main]

use fastmock_core::protobuf::{add_descriptor_set, decode_bounded, message_from_json};
use libfuzzer_sys::fuzz_target;
use prost_reflect::DescriptorPool;
use prost_reflect::prost::Message;

fuzz_target!(|data: &[u8]| {
    let (desc, msg) = match data.iter().position(|b| *b == 0xff) {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (data, &[][..]),
    };
    let mut pool = DescriptorPool::new();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let added = add_descriptor_set(&mut pool, desc);
    std::panic::set_hook(hook);
    if added.is_err() {
        return;
    }
    if pool.get_file_by_name("google/protobuf/any.proto").is_none()
        && let Some(any) = DescriptorPool::global().get_file_by_name("google/protobuf/any.proto")
    {
        let _ = pool.add_file_descriptor_proto(any.file_descriptor_proto().clone());
    }
    let json = serde_json::from_slice::<serde_json::Value>(msg).ok();
    for m in pool.all_messages().take(8) {
        let _ = decode_bounded(m.clone(), msg);
        if let Some(v) = &json
            && let Ok(built) = message_from_json(m, v)
        {
            let _ = built.encode_to_vec();
        }
    }
});
