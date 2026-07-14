//! The jesus-loop slash commands (/take-the-wheel /steer /park /sermon
//! /wheel-status) — a supervisor loop that walks a task through nine Genesis
//! days and refuses to let the agent end a turn until the work ships.
//!
//! This module is the whole graff-side surface of the plugin: one tryHandle()
//! in the handleCommand chain plus five catalog entries. Nothing else in the
//! harness knows the plugin exists. The loop itself is driven by a turn_end
//! hook (exit 2 → stderr becomes the next turn; see hooks.zig), which is a
//! generic mechanism — this file only starts/steers/stops the sessions.
//!
//! Every command is a thin shell-out to the plugin's own scripts, so the
//! Genesis-day logic stays in one harness-agnostic place (core/loop.sh) shared
//! with the Claude Code / Codex / opencode adapters. Delete this file and the
//! catalog entries and graff is exactly as it was.
//!
//! State lives in .harness/ (graff's settings dir), the same way the other
//! adapters use .claude/ or .codex/.

const std = @import("std");
const Io = std.Io;
const Allocator = std.mem.Allocator;

const main_mod = @import("main.zig");
const agent_mod = @import("agent.zig");
const provider_mod = @import("provider.zig");
const jobs = @import("jobs.zig");
const repl_glue = @import("repl_glue.zig");
const ansi = @import("ansi.zig");
const style = &ansi.style;

const Agent = agent_mod.Agent;
const Keys = provider_mod.Keys;

/// graff's state dir — the twin of .claude/ and .codex/ for the other adapters.
pub const state_dir = ".harness";

/// Where the plugin is installed, in resolution order:
///   1. $JL_PLUGIN_ROOT            — explicit override
///   2. .harness/plugins/jesus-loop — project-local install
///   3. ~/.graff/plugins/jesus-loop — user-level install
/// Returns null when no candidate holds a readable scripts/setup-wheel.sh, so
/// the commands can print an install hint instead of a confusing exec failure.
pub fn resolveRoot(io: Io, arena: Allocator) ?[]const u8 {
    var candidates: std.ArrayList([]const u8) = .empty;
    if (main_mod.g_jl_root_env.len > 0) candidates.append(arena, main_mod.g_jl_root_env) catch {};
    candidates.append(arena, state_dir ++ "/plugins/jesus-loop") catch {};
    if (main_mod.g_home_env.len > 0) {
        if (std.fmt.allocPrint(arena, "{s}/.graff/plugins/jesus-loop", .{main_mod.g_home_env})) |p| {
            candidates.append(arena, p) catch {};
        } else |_| {}
    }

    for (candidates.items) |root| {
        const probe = std.fmt.allocPrint(arena, "{s}/scripts/setup-wheel.sh", .{root}) catch continue;
        _ = Io.Dir.cwd().readFileAlloc(io, probe, arena, .limited(1 << 20)) catch continue;
        return root;
    }
    return null;
}

/// Split a command tail into argv, honouring "double quotes" so a multi-word
/// task or north star survives as ONE argument. Everything else splits on
/// whitespace. No shell is involved anywhere in this module — argv goes
/// straight to the script — so quotes are the only metacharacter that matters.
pub fn tokenize(arena: Allocator, tail: []const u8) ![]const []const u8 {
    var argv: std.ArrayList([]const u8) = .empty;
    var cur: std.ArrayList(u8) = .empty;
    var in_quote = false;
    var has_cur = false;
    for (tail) |c| {
        if (c == '"') {
            in_quote = !in_quote;
            has_cur = true; // `""` is a real (empty) argument
            continue;
        }
        if (!in_quote and (c == ' ' or c == '\t')) {
            if (has_cur) {
                try argv.append(arena, try arena.dupe(u8, cur.items));
                cur.clearRetainingCapacity();
                has_cur = false;
            }
            continue;
        }
        try cur.append(arena, c);
        has_cur = true;
    }
    if (has_cur) try argv.append(arena, try arena.dupe(u8, cur.items));
    return argv.items;
}

/// Run `bash <root>/scripts/<script> --state-dir .harness <args...>` and print
/// what it said. Returns the captured stdout (arena-owned) so /take-the-wheel
/// can hand the task to the model, or null if the script failed.
fn runScript(
    root: *Agent,
    arena: Allocator,
    plugin_root: []const u8,
    script: []const u8,
    args: []const []const u8,
    out: *Io.Writer,
) !?[]const u8 {
    const path = try std.fmt.allocPrint(arena, "{s}/scripts/{s}", .{ plugin_root, script });

    var argv: std.ArrayList([]const u8) = .empty;
    try argv.append(arena, "bash");
    try argv.append(arena, path);
    try argv.append(arena, "--state-dir");
    try argv.append(arena, state_dir);
    for (args) |a| try argv.append(arena, a);

    // 60s: setup-wheel shells out to git; the rest are near-instant. A hung
    // script must never wedge the REPL.
    const run = jobs.runCapped(root.gpa, root.io, argv.items, 256 * 1024, 32 * 1024, 60_000) catch |e| {
        try out.print("{s}jesus-loop: could not run {s} ({t}){s}\n", .{ style.yellow, script, e, style.reset });
        try out.flush();
        return null;
    };
    defer root.gpa.free(run.stdout);
    defer root.gpa.free(run.stderr);

    if (run.stdout.len > 0) try out.print("{s}", .{run.stdout});
    if (run.stderr.len > 0) try out.print("{s}{s}{s}\n", .{ style.dim, std.mem.trim(u8, run.stderr, " \t\r\n"), style.reset });
    try out.flush();
    return try arena.dupe(u8, run.stdout);
}

/// Run the turn_end hook once, right now, and queue whatever it wants to say as
/// the next turn — the same exit-2/stderr contract mainloop uses, so the first
/// Genesis day is produced by exactly the code that produces every later one.
/// Silent when the hook declines to drive (exit != 2): a freshly set-up wheel
/// always has something to say, so that only happens if the loop is already
/// parked or shipped, and then there is no first turn to hand out.
fn firstTurn(root: *Agent, arena: Allocator, plugin_root: []const u8, out: *Io.Writer) !void {
    const hook = try std.fmt.allocPrint(arena, "{s}/adapters/codegraff/stop-hook.sh", .{plugin_root});
    const run = jobs.runCapped(root.gpa, root.io, &.{ "bash", hook }, 4096, 256 * 1024, 60_000) catch |e| {
        try out.print("{s}jesus-loop: could not start the loop ({t}) — the wheel is set up, but nothing is driving it{s}\n", .{ style.yellow, e, style.reset });
        try out.flush();
        return;
    };
    defer root.gpa.free(run.stdout);
    defer root.gpa.free(run.stderr);

    const drives = switch (run.term) {
        .exited => |code| code == 2,
        else => false,
    };
    if (drives and run.stderr.len > 0) repl_glue.pushSteer(run.stderr);
}

/// Print the install hint when the plugin isn't on disk.
fn missing(out: *Io.Writer) !bool {
    try out.print(
        "{s}jesus-loop is not installed.{s}\n" ++
            "  install: git clone https://github.com/lekt9/the-motherfucking-gaystack {s}/plugins/jesus-loop \\\n" ++
            "             && bash {s}/plugins/jesus-loop/scripts/install.sh --harness codegraff\n" ++
            "  or point $JL_PLUGIN_ROOT at an existing checkout.\n",
        .{ style.yellow, style.reset, state_dir, state_dir },
    );
    try out.flush();
    return true;
}

pub fn tryHandle(root: *Agent, keys: *Keys, arena: Allocator, line: []const u8, out: *Io.Writer) !bool {
    _ = keys;

    const Cmd = struct { name: []const u8, script: []const u8 };
    const table = [_]Cmd{
        .{ .name = "/take-the-wheel", .script = "setup-wheel.sh" },
        .{ .name = "/steer", .script = "steer.sh" },
        .{ .name = "/park", .script = "park.sh" },
        .{ .name = "/sermon", .script = "sermon.sh" },
        .{ .name = "/wheel-status", .script = "wheel-status.sh" },
    };

    for (table) |cmd| {
        // Match "/foo" exactly or "/foo <args...>" — never "/foobar".
        const is_bare = std.mem.eql(u8, line, cmd.name);
        const has_args = line.len > cmd.name.len and
            std.mem.startsWith(u8, line, cmd.name) and
            (line[cmd.name.len] == ' ' or line[cmd.name.len] == '\t');
        if (!is_bare and !has_args) continue;

        const plugin_root = resolveRoot(root.io, arena) orelse return missing(out);
        const tail = if (has_args) std.mem.trim(u8, line[cmd.name.len..], " \t") else "";
        const args = try tokenize(arena, tail);

        if (std.mem.eql(u8, cmd.name, "/take-the-wheel")) {
            if (args.len == 0) {
                try out.print("usage: /take-the-wheel <task> [--session NAME] [--layers a,b,c] [--no-plan]\n", .{});
                try out.flush();
                return true;
            }
            // Set the wheel up (the banner goes to the user, not the model)...
            _ = try runScript(root, arena, plugin_root, cmd.script, args, out) orelse return true;

            // ...then drive the first Genesis day NOW, by running the very hook
            // that drives every later one. graff shows slash-command output to
            // the user only, so something has to hand the model its first turn.
            // Seeding it with the banner instead was a trap: the model gets a
            // blob describing the plugin, wanders off reading the plugin's own
            // scripts, and never ends the turn — so turn_end never fires and the
            // loop never actually takes the wheel. Handing it Day 1 directly
            // means turn one is already the loop's, and there is exactly one
            // code path (the hook) that produces day prompts.
            try firstTurn(root, arena, plugin_root, out);
            return true;
        }

        _ = try runScript(root, arena, plugin_root, cmd.script, args, out);
        return true;
    }
    return false;
}

test "tokenize: quoted multi-word args survive as one argument" {
    var arena_state = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena_state.deinit();
    const a = arena_state.allocator();

    const argv = try tokenize(a, "--session refactor \"Pull auth out of routes\"");
    try std.testing.expectEqual(@as(usize, 3), argv.len);
    try std.testing.expectEqualStrings("--session", argv[0]);
    try std.testing.expectEqualStrings("refactor", argv[1]);
    try std.testing.expectEqualStrings("Pull auth out of routes", argv[2]);
}

test "tokenize: bare words, extra whitespace, empty tail" {
    var arena_state = std.heap.ArenaAllocator.init(std.testing.allocator);
    defer arena_state.deinit();
    const a = arena_state.allocator();

    try std.testing.expectEqual(@as(usize, 0), (try tokenize(a, "")).len);
    const argv = try tokenize(a, "  build   a  blog ");
    try std.testing.expectEqual(@as(usize, 3), argv.len);
    try std.testing.expectEqualStrings("build", argv[0]);
    try std.testing.expectEqualStrings("blog", argv[2]);
}
