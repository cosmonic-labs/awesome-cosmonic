# drop-notify

The most basic example of the file trigger. Upload a file in a web page; the
trigger notices it in the workload's `/inbox` folder and tells the workload,
and the page pops up a browser notification and a small prompt.

One component does everything:

- `cosmonic:watch/source` lets the trigger list and read the workload's own `/inbox`.
- `cosmonic:watch/handler` (`on-file`) records each delivered file.
- `wasi:http/handler` serves the page and three routes.

| Route | What it does |
|---|---|
| `GET /` | the page: file picker, **Upload**, list of received files; asks for notification permission, polls `/events` every 2 s |
| `POST /upload?name=<file>` | writes the body to `/inbox/<file>`; refuses names with `/`, `..` or a leading `.`, and bodies over 20 MB |
| `GET /events?after=<seq>` | events newer than `seq`, as JSON |
| `POST /delete?name=<file>` | removes `/inbox/<file>` |

For each new event the page raises a notification "File received: <name>" with
the size, and shows a card: "Received <name> (<size>)", "Content hash
<12 characters>", "Delivery attempt <n>", and **Keep** / **Delete** buttons.
Events already present when the page opens are listed without a prompt.

## Run it

Tested with Cosmonic Desktop 0.5.34 and the `file-trigger` plugin installed
under that id.

1. **Build:** `wash build` (in this folder). Output:
   `target/wasm32-wasip2/release/drop_notify.wasm`.
2. **Push:** push that file to a registry Desktop can reach and note the image
   name (for example `wash oci push localhost:5000/drop-notify:0.1.0 target/wasm32-wasip2/release/drop_notify.wasm`).
3. **Apply:** `mkdir -p ~/drop-notify-inbox`, put the image and that absolute
   folder into `deploy/workload.yaml` in place of `__IMAGE__` and `__INBOX_DIR__`,
   and apply it with your usual way of applying a workload. Then open
   <http://drop-notify.localhost:8200>, allow notifications, choose a file and
   press **Upload**.

A file also counts when you copy it into the host folder yourself.

## Guarantees

- A file is delivered once its size and modification time have stayed the same for
  `settle` (2 s), so a file still being uploaded is not announced. Delivery can lag
  by `settle` plus one `poll-interval` (2 s).
- Uploads are written to a hidden `.upload-<name>` file and renamed when complete.
- The trigger delivers at least once. A file whose content was already delivered
  (same hash) is not delivered again, so uploading identical content twice gives one
  notification.
- Names with `/`, `..` or a leading `.` are refused; the trigger cannot read outside
  `/inbox`.

## Limits of this implementation

- **The notification comes from the browser tab, not macOS.** The workload's sandbox
  has no access to OS notifications, so the page raises it with the Web
  Notifications API. It appears only while a tab is open and permission is granted;
  the page polls every 2 s.
- **Events are not held in the component's memory.** A component instance lives for
  one call, so a variable would not survive from `on-file` to the next `GET /events`.
  The last 100 events are kept in a hidden file, `/inbox/.events`, in the same folder
  (hidden from the trigger and from uploads). The file belongs to the host folder, not
  to the plugin; deleting it clears the list. (The original brief said "in memory
  only".)
- **One watch**, `inbox`, for the folder `.`; any other watch name is refused.
- **Keep** only dismisses the card; **Delete** removes the file but does not remove
  its entry from the list (it is shown struck through, for this page only).
- No authentication: anyone who can reach `drop-notify.localhost:8200` can upload
  and delete.
- Not recursive: files in sub-folders of `/inbox` are not seen.
