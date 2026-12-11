//! The Lua scripts the Redis backend runs, and the decoding of the GCRA script's reply.

use crate::{GcraDecision, GcraError};
use std::time::Duration;

/// `increment` as one atomic script: Redis runs a script without interleaving other commands.
///
/// A value that is not a non-negative integer, a key of another type, or an overflowing result
/// returns `false` (nil) and leaves the key unchanged; `INCRBY` does the 64-bit arithmetic and
/// rejects leading zeros. The new value is returned as the stored string: Lua numbers are
/// doubles, so returning `INCRBY`'s integer through Lua would round values above 2^53. The TTL
/// (`ARGV[2]`) applies only when the key was created: `0` deletes it again (nothing is retained),
/// and a TTL Redis rejects behaves like `0` rather than leaving a counter that never expires.
pub(super) const INCREMENT_SCRIPT: &str = r"
local current = redis.pcall('GET', KEYS[1])
if type(current) == 'table' then
    return false
end
if current and not string.match(current, '^%d+$') then
    return false
end
local incremented = redis.pcall('INCRBY', KEYS[1], ARGV[1])
if type(incremented) == 'table' then
    return false
end
local next_value = redis.call('GET', KEYS[1])
if not current then
    if tonumber(ARGV[2]) == 0 then
        redis.call('DEL', KEYS[1])
    else
        local expired = redis.pcall('EXPIRE', KEYS[1], ARGV[2])
        if type(expired) == 'table' then
            redis.call('DEL', KEYS[1])
        end
    end
end
return next_value
";

/// A cache-group lookup as one atomic script (see `crate::group`). `KEYS` are the generation key
/// of each level, root first, then the entry key; `ARGV` is the generation a missing level gets
/// (16 random bytes), the fill window in milliseconds and the version of the marker a miss leaves
/// (16 random bytes, the length of every version).
///
/// An entry is stored as `tag .. version .. kind .. value`, where `tag` is the concatenation of
/// the level generations it was filled under and `kind` is `v` (a value) or `m` (a miss marker,
/// no value). Replies: `{version, value}` a hit, `{version}` a miss, the version being a
/// live marker's (shared by concurrent misses) or the new marker's. A miss also keeps every
/// level's generation live for the window, so the fill finds them.
///
/// `PTTL` is a "random" command before Redis 7, so the script replicates its effects (Redis 5
/// and 6 with `lua-replicate-commands no` would refuse a write after it otherwise).
pub(super) const GROUP_LOOKUP_SCRIPT: &str = r"
redis.replicate_commands()
local depth = #KEYS - 1
local window = tonumber(ARGV[2])
local tag = ''
for i = 1, depth do
    local generation = redis.call('GET', KEYS[i])
    if not generation then
        generation = ARGV[1]
        redis.call('SET', KEYS[i], generation, 'PX', ARGV[2])
    end
    tag = tag .. generation
end
local entry = KEYS[depth + 1]
local head = #tag + #ARGV[3]
local slot = redis.call('GET', entry)
if slot and #slot > head and string.sub(slot, 1, #tag) == tag then
    local version = string.sub(slot, #tag + 1, head)
    local kind = string.sub(slot, head + 1, head + 1)
    if kind == 'v' then
        return {version, string.sub(slot, head + 2)}
    end
    if kind == 'm' then
        return {version}
    end
end
redis.call('SET', entry, tag .. ARGV[3] .. 'm', 'PX', ARGV[2])
for i = 1, depth do
    if redis.call('PTTL', KEYS[i]) < window then
        redis.call('PEXPIRE', KEYS[i], ARGV[2])
    end
end
return {ARGV[3]}
";

/// A cache-group fill as one atomic compare-and-set. `KEYS` as for [`GROUP_LOOKUP_SCRIPT`];
/// `ARGV` is the version the lookup saw, the new version, the value and the TTL in milliseconds.
/// It stores only when the entry still holds that version under the *current* generations of
/// every level. Versions are random and never repeat, and the lookup wrote or read that version
/// under the generations it saw, so this one comparison fails after any invalidation of a level
/// (a missing or new generation changes the current tag), delete or other fill in between. It
/// first keeps every generation live at least as long as the entry, then stores it: a generation
/// never expires under a live entry, and expires on its own once no entry needs it. Extending
/// first means a refused `PEXPIRE` (an ACL) aborts the script before anything is published. A TTL
/// of `0` removes the entry instead. Replies `1` when stored, `0` otherwise.
pub(super) const GROUP_FILL_SCRIPT: &str = r"
redis.replicate_commands()
local depth = #KEYS - 1
local tag = ''
for i = 1, depth do
    local generation = redis.call('GET', KEYS[i])
    if not generation then
        return 0
    end
    tag = tag .. generation
end
local entry = KEYS[depth + 1]
local head = #tag + #ARGV[1]
local slot = redis.call('GET', entry)
if not slot or #slot <= head or string.sub(slot, 1, head) ~= tag .. ARGV[1] then
    return 0
end
local ttl = tonumber(ARGV[4])
if ttl == 0 then
    redis.call('DEL', entry)
    return 0
end
for i = 1, depth do
    if redis.call('PTTL', KEYS[i]) < ttl then
        redis.call('PEXPIRE', KEYS[i], ARGV[4])
    end
end
redis.call('SET', entry, tag .. ARGV[2] .. 'v' .. ARGV[3], 'PX', ARGV[4])
return 1
";

/// The time source of [`GCRA_SCRIPT`]: the Redis server clock, read inside the script, so every
/// instance decides with one clock. `redis.replicate_commands()` comes first: Redis 5 and 6 with
/// `lua-replicate-commands no` reject a write after `TIME` unless the script replicates its
/// effects (the default from Redis 5, and the only mode from Redis 7, where the call is a no-op).
const GCRA_TIME_FROM_SERVER: &str = r"
redis.replicate_commands()
local server_time = redis.call('TIME')
local now = tonumber(server_time[1]) * 1000000 + tonumber(server_time[2])
";

/// `gcra_acquire`'s arithmetic, `gcra::step` line for line, after a time source has set `now`.
///
/// `ARGV` is the period and the burst, validated in Rust so every value stays below 2^53 and
/// Lua's doubles compute exactly. Replies: `{1, remaining}` admitted, `{0, retry_after_micros}`
/// limited (nothing written), `{2, 0}` a clock out of range, `false` (nil) a key of another type
/// or a stored value that is not a canonical TAT below 2^53 (nothing written). The type is read
/// with `TYPE`, so any other error (a permission error, say) aborts the script and surfaces as
/// a command error, not as corrupt state.
///
/// The key's expiry is absolute (`PEXPIREAT`, available on Redis 5.0, unlike `SET … PXAT`), so it
/// does not depend on when the write runs: the key lives through the millisecond
/// `ceil(TAT / 1000) + 1` and is gone after it, never before its TAT and at most two
/// milliseconds after. The extra millisecond keeps the deadline in the future even if the
/// server's clock ticks into the next millisecond between `TIME` and `PEXPIREAT` (a deadline at
/// or before the current millisecond deletes the key at once). The `SET` already carries a
/// relative `PX` to about the same deadline, so a refused `PEXPIREAT` (an ACL, a renamed
/// command) still leaves a key that expires. Numbers are written with `%.0f`, since `tostring`
/// switches to exponent notation.
pub(super) const GCRA_BODY: &str = r"
if now < 0 or now > 4503599627370496 then
    return {2, 0}
end
local period = tonumber(ARGV[1])
local burst = tonumber(ARGV[2])
local kind = redis.call('TYPE', KEYS[1])['ok']
if kind ~= 'none' and kind ~= 'string' then
    return false
end
local tat = now
if kind == 'string' then
    local stored = redis.call('GET', KEYS[1])
    if #stored > 16 or not (stored == '0' or string.match(stored, '^[1-9]%d*$')) then
        return false
    end
    local parsed = tonumber(stored)
    if parsed > 9007199254740991 then
        return false
    end
    if parsed > tat then
        tat = parsed
    end
end
local ahead = tat - now
local tolerance = (burst - 1) * period
if ahead > tolerance then
    return {0, math.min(ahead - tolerance, period)}
end
local new_tat = tat + period
if new_tat > 9007199254740991 then
    return false
end
local slack = tolerance - ahead
local remaining = math.floor(slack / period)
if (remaining + 1) * period <= slack then
    remaining = remaining + 1
elseif remaining * period > slack then
    remaining = remaining - 1
end
local deadline = math.ceil(new_tat / 1000) + 1
redis.call('SET', KEYS[1], string.format('%.0f', new_tat), 'PX', string.format('%.0f', deadline - math.floor(now / 1000)))
redis.call('PEXPIREAT', KEYS[1], string.format('%.0f', deadline))
return {1, remaining}
";

/// The production GCRA script: the server clock, then the shared arithmetic.
pub(super) fn gcra_script() -> String {
    format!("{GCRA_TIME_FROM_SERVER}{GCRA_BODY}")
}

/// Decodes the script's reply.
#[expect(
    clippy::map_err_ignore,
    reason = "the conversion error says only that the reply is out of range, which `CorruptState` states"
)]
pub(super) fn gcra_decision_from_reply(
    reply: Option<(i64, i64)>,
) -> std::result::Result<GcraDecision, GcraError> {
    match reply {
        Some((1, remaining)) => u32::try_from(remaining)
            .map(|remaining| GcraDecision::Allowed { remaining })
            .map_err(|_| GcraError::CorruptState),
        Some((0, micros)) => u64::try_from(micros)
            .ok()
            .filter(|micros| *micros > 0)
            .map(|micros| GcraDecision::Limited {
                retry_after: Duration::from_micros(micros),
            })
            .ok_or(GcraError::CorruptState),
        Some((2, _)) => Err(GcraError::ClockOutOfRange),
        _ => Err(GcraError::CorruptState),
    }
}
