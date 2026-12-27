use windows::Win32::System::EventLog::{
    EVT_HANDLE, EvtFormatMessage, EvtFormatMessageEvent, EvtFormatMessageKeyword,
    EvtFormatMessageOpcode, EvtFormatMessageTask, EvtOpenPublisherMetadata,
};
use windows::core::HSTRING;

use super::{
    format_cache::{Field, PublisherCache},
    subscription::PublisherHandle,
};

/// Resolves task, opcode, and keyword names from provider metadata via `EvtFormatMessage`.
pub(super) fn resolve_event_metadata(
    publisher_cache: &mut PublisherCache<PublisherHandle>,
    event_handle: EVT_HANDLE,
    provider_name: &str,
    task: u16,
    opcode: u8,
    keywords: u64,
) -> (Option<String>, Option<String>, Vec<String>) {
    if task == 0 && opcode == 0 && keywords == 0 {
        return (None, None, Vec::new());
    }
    let Some(publisher) = publisher_cache.get_or_open(provider_name, open_publisher) else {
        return (None, None, Vec::new());
    };

    let mut resolve = |field| {
        publisher.resolve(
            field,
            || open_publisher(provider_name),
            |publisher| {
                let flag = match field {
                    Field::Task(_) => EvtFormatMessageTask,
                    Field::Opcode { .. } => EvtFormatMessageOpcode,
                    Field::Keywords(_) => EvtFormatMessageKeyword,
                };
                format_metadata_field(EVT_HANDLE(publisher.0), event_handle, flag.0)
            },
        )
    };
    let task_name = resolve(Field::Task(task));
    let opcode_name = resolve(Field::Opcode { task, opcode });
    let keyword_str = resolve(Field::Keywords(keywords));

    let keyword_names = if let Some(s) = keyword_str {
        s.split(';')
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect()
    } else {
        Vec::new()
    };

    (task_name, opcode_name, keyword_names)
}

fn open_publisher(provider_name: &str) -> Option<PublisherHandle> {
    let provider = HSTRING::from(provider_name);
    // SAFETY: provider is a live, nul-terminated string. PublisherHandle owns the result.
    unsafe { EvtOpenPublisherMetadata(None, &provider, None, 0, 0) }
        .ok()
        .map(|handle| PublisherHandle(handle.0))
}

fn format_metadata_field(
    metadata_handle: EVT_HANDLE,
    event_handle: EVT_HANDLE,
    flags: u32,
) -> Option<String> {
    let mut buffer_used: u32 = 0;
    // SAFETY: both handles remain live during the size query and buffer_used is writable.
    let _ = unsafe {
        EvtFormatMessage(
            metadata_handle,
            event_handle,
            0,
            None,
            flags,
            None,
            &raw mut buffer_used,
        )
    };

    if buffer_used == 0 || buffer_used > 4096 {
        return None;
    }

    let mut buffer = vec![0u16; buffer_used as usize];
    let mut actual_used: u32 = 0;
    // SAFETY: the same live handles are used with the sized UTF-16 buffer and a valid output pointer.
    let result = unsafe {
        EvtFormatMessage(
            metadata_handle,
            event_handle,
            0,
            None,
            flags,
            Some(&mut buffer),
            &raw mut actual_used,
        )
    };

    if result.is_err() {
        return None;
    }

    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    let s = String::from_utf16_lossy(&buffer[..len]);
    if s.is_empty() { None } else { Some(s) }
}

/// Renders a human-readable event message using the Windows `EvtFormatMessage` API.
pub(super) fn format_event_message(
    publisher_cache: &mut PublisherCache<PublisherHandle>,
    event_handle: EVT_HANDLE,
    provider_name: &str,
) -> Option<String> {
    let publisher = publisher_cache.get_or_open(provider_name, open_publisher)?;
    let metadata_handle = EVT_HANDLE(publisher.handle.0);
    let flags = EvtFormatMessageEvent.0;
    let max_size = 64 * 1024;

    let mut buffer_used: u32 = 0;
    // SAFETY: both handles remain live during the size query and buffer_used is writable.
    let _ = unsafe {
        EvtFormatMessage(
            metadata_handle,
            event_handle,
            0,
            None,
            flags,
            None,
            &raw mut buffer_used,
        )
    };

    if buffer_used == 0 || buffer_used as usize > max_size {
        return None;
    }

    let mut buffer = vec![0u16; buffer_used as usize];
    let mut actual_used: u32 = 0;
    // SAFETY: the same live handles are used with the sized UTF-16 buffer and a valid output pointer.
    let result = unsafe {
        EvtFormatMessage(
            metadata_handle,
            event_handle,
            0,
            None,
            flags,
            Some(&mut buffer),
            &raw mut actual_used,
        )
    };

    if result.is_err() {
        return None;
    }

    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    let s = String::from_utf16_lossy(&buffer[..len]);
    if s.is_empty() { None } else { Some(s) }
}
