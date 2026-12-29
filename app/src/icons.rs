use rune::Icon;
use tally_core::config::{ToolbarItem, ViewMode};
use tally_core::entry::{GroupKey, SortKey};

use crate::lucide;

pub fn action(label: &str) -> Option<&'static Icon> {
    Some(match label {
        "Mount" => &lucide::PLUG,
        "Unmount" | "Disconnect" => &lucide::UNPLUG,
        "Eject" => &lucide::EJECT,
        "Unlock" => &lucide::LOCK_OPEN,
        "Open" => &lucide::FOLDER_OPEN,
        "Browse Archive" => &lucide::FOLDER_ARCHIVE,
        "Show in Containing Folder" => &lucide::FOLDER,
        "Quick Look" => &lucide::EYE,
        "Open With…" => &lucide::APP_WINDOW,
        "Cut" => &lucide::SCISSORS,
        "Copy" => &lucide::COPY,
        "Move To…" => &lucide::FOLDER_INPUT,
        "Copy Path" => &lucide::ROUTE,
        "Copy Name" => &lucide::TYPE,
        "Copy URI" => &lucide::GLOBE,
        "Paste" => &lucide::CLIPBOARD_PASTE,
        "Rename" | "Edit Location" => &lucide::PENCIL_LINE,
        "Create Link" => &lucide::LINK,
        "Run as Program" => &lucide::PLAY,
        "Run in Terminal" => &lucide::TERMINAL,
        "Send Files…" => &lucide::SEND,
        "Copy Address" => &lucide::HASH,
        "Hide Section" => &lucide::EYE_OFF,
        "Tailscale Settings" => &lucide::SETTINGS,
        "Disconnect Tailscale" => &lucide::UNPLUG,
        "Open Terminal" | "Open Terminal Here" => &lucide::SQUARE_TERMINAL,
        "Scripts…" => &lucide::FILE_CODE,
        "Plugins…" | "Manage Plugins" => &lucide::PLUG,
        "Compress…" => &lucide::ARCHIVE,
        "Extract Here" | "Extract All Here" => &lucide::ARCHIVE_RESTORE,
        "Extract To…" | "Extract All To…" => &lucide::FOLDER_OUTPUT,
        "Move to Trash" | "Empty Trash" | "Delete Permanently" => &lucide::TRASH_2,
        "Restore" | "Undo" => &lucide::UNDO_2,
        "Redo" => &lucide::REDO_2,
        "Properties" => &lucide::INFO,
        "New Tab" | "Open in New Tab" | "Move Right Pane to New Tab" => &lucide::PLUS,
        "New Window" | "Open in New Window" | "Move to New Window" => {
            &lucide::SQUARE_ARROW_OUT_UP_RIGHT
        }
        "Split View" | "Open in Split View" => &lucide::COLUMNS_2,
        "Unsplit" => &lucide::FOLD_HORIZONTAL,
        "Swap Panes" | "Switch Pane" => &lucide::ARROW_LEFT_RIGHT,
        "Next Tab" | "Forward" => &lucide::ARROW_RIGHT,
        "Previous Tab" | "Back" => &lucide::ARROW_LEFT,
        "Close Tab" | "Close Pane" | "Cancel Removal" | "Remove from Recent" => &lucide::X,
        "Clear Recent…" => &lucide::LIST_X,
        "Pin to Sidebar" => &lucide::PIN,
        "Unpin from Sidebar" => &lucide::PIN_OFF,
        "New Folder" => &lucide::FOLDER_PLUS,
        "New File" => &lucide::FILE_PLUS,
        "Select All" => &lucide::SQUARE_DASHED,
        "Refresh" | "Rebuild Search Index" => &lucide::REFRESH_CW,
        "Parent Folder" => &lucide::ARROW_UP,
        "Home Folder" => &lucide::HOUSE,
        "Grid" | "Grid View" => &lucide::LAYOUT_GRID,
        "List" | "List View" => &lucide::LIST,
        "Columns" | "Columns View" => &lucide::COLUMNS_3,
        "Sort By" => &lucide::ARROW_UP_DOWN,
        "Group By" => &lucide::GROUP,
        "Folders First" => &lucide::FOLDER,
        "Hidden Last" => &lucide::ARROW_DOWN_TO_LINE,
        "Show Hidden Files" => &lucide::EYE_OFF,
        "Show Preview" => &lucide::PANEL_RIGHT,
        "Show Sidebar" => &lucide::PANEL_LEFT,
        "Larger Icons" | "Larger Interface" => &lucide::PLUS,
        "Smaller Icons" | "Smaller Interface" => &lucide::MINUS,
        "Default Icon Size" | "Default Interface Size" => &lucide::ROTATE_CCW,
        "Search Files" => &lucide::SEARCH,
        "Go to Folder…" => &lucide::FOLDER_SEARCH,
        "File Operations" => &lucide::LIST_CHECKS,
        "Settings" => &lucide::SETTINGS,
        "Keyboard Shortcuts" => &lucide::KEYBOARD,
        "Command Palette" => &lucide::COMMAND,
        "Send To…" => &lucide::SEND,
        "Network" => &lucide::GLOBE,
        "Connect to Server…" => &lucide::PLUG,
        "Receive Files" => &lucide::INBOX,
        "Quit Tally" => &lucide::LOG_OUT,
        _ => return None,
    })
}

pub fn view(mode: ViewMode) -> &'static Icon {
    match mode {
        ViewMode::Grid => &lucide::LAYOUT_GRID,
        ViewMode::List => &lucide::LIST,
        ViewMode::Miller => &lucide::COLUMNS_3,
    }
}

pub fn field(key: SortKey) -> &'static Icon {
    match key {
        SortKey::Name => &lucide::ARROW_DOWN_A_Z,
        SortKey::Type => &lucide::SHAPES,
        SortKey::Size => &lucide::RULER,
        SortKey::Modified => &lucide::CALENDAR,
        SortKey::Accessed => &lucide::CALENDAR_CLOCK,
        SortKey::Created => &lucide::CALENDAR_PLUS,
        SortKey::Owner => &lucide::USER,
        SortKey::Group => &lucide::USERS,
        SortKey::Permissions => &lucide::SHIELD,
        SortKey::Location => &lucide::MAP_PIN,
        SortKey::Items => &lucide::HASH,
    }
}

pub fn group(key: GroupKey) -> &'static Icon {
    match key {
        GroupKey::None => &lucide::MINUS,
        GroupKey::Type => field(SortKey::Type),
        GroupKey::Modified => field(SortKey::Modified),
    }
}

pub fn toolbar(item: ToolbarItem) -> &'static Icon {
    match item {
        ToolbarItem::Sidebar => &lucide::PANEL_LEFT,
        ToolbarItem::Back => &lucide::ARROW_LEFT,
        ToolbarItem::Forward => &lucide::ARROW_RIGHT,
        ToolbarItem::Parent => &lucide::ARROW_UP,
        ToolbarItem::Location => &lucide::FOLDER,
        ToolbarItem::Search => &lucide::SEARCH,
        ToolbarItem::NewFolder => &lucide::FOLDER_PLUS,
        ToolbarItem::EmptyTrash => &lucide::TRASH_2,
        ToolbarItem::Sort => &lucide::ARROW_UP_DOWN,
        ToolbarItem::View => &lucide::LAYOUT_GRID,
        ToolbarItem::Menu => &lucide::ELLIPSIS,
        ToolbarItem::Preview => &lucide::PANEL_RIGHT,
    }
}
