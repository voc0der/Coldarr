# Notifications

Coldarr can send a summary whenever a scheduled or manual task finishes. Under
**Settings > Notifications**, pick where it goes under **Service**, fill in the
URL, and select **Send test notification** before saving.

| Service | Sends to |
| --- | --- |
| Apprise (the default) | Your own [Apprise API](https://github.com/caronc/apprise-api) endpoint, which passes it on to any service Apprise supports |
| Discord | A channel, through a webhook |
| Custom (JSON webhook) | Any URL that takes JSON, in a format you write |

One service is used at a time. Each keeps its own URL, so switching back to one
doesn't mean entering it again. **Remove** deletes the URL of the service that's
selected.

URLs and headers are [stored encrypted](connections.md) and never shown again,
since either can be enough to post as you. The other settings are in
`coldarr.yaml`:

```yaml
notifications:
  service: discord   # apprise (the default), discord, or custom
  verbose: false     # also one notification per item, not only a summary
  markdown: false    # bold labels and code spans; Discord always gets them
  tag: ""            # Apprise only
```

## Apprise

Enter the endpoint's notify URL, such as
`https://notify.example.com/notify/apprise`. If its targets have tags, set the
**Tag** to reach: an endpoint that routes by tag answers a request without one
with status 424.

## Discord

In Discord, open the channel's settings, go to **Integrations > Webhooks**,
create a webhook, and copy its URL into Coldarr. Messages have a colored bar:
green for success, yellow for a warning, red for a failure, and blue for
anything else.

Discord only takes a few messages at a time. With Verbose on, the notifications
of a large move arrive as fast as Discord allows.

## Custom webhook

Coldarr sends a `POST` request with the JSON you write. In any text in it, these
are filled in for each notification:

| Placeholder | Becomes |
| --- | --- |
| `{{title}}` | What happened, such as `Scheduled apply finished` |
| `{{body}}` | The details, such as `moved 3, failed 0` |
| `{{level}}` | `info`, `success`, `warning`, or `failure` |

A placeholder has to be inside quotes. Quotes and line breaks in a title or
message are escaped for you.

Headers go one per line, as `Name: value`. Put tokens there or in the URL rather
than in the JSON, which is kept in `coldarr.yaml` as you wrote it. Changing the
URL means entering the headers again.

=== "ntfy"

    The URL is the server's own, without a topic: `https://ntfy.sh` or your
    server. For a protected topic, add the header `Authorization: Bearer <token>`.

    ```json
    {
      "topic": "coldarr",
      "title": "{{title}}",
      "message": "{{body}}",
      "tags": ["{{level}}"]
    }
    ```

=== "Gotify"

    The URL is `https://gotify.example.com/message`, with the header
    `X-Gotify-Key: <app token>`.

    ```json
    {
      "title": "{{title}}",
      "message": "{{body}}",
      "priority": 5
    }
    ```

=== "Slack"

    The URL is that of an incoming webhook.

    ```json
    {
      "text": "{{title}}: {{body}}"
    }
    ```

If nothing arrives, the log says why on a line starting with `notify:`.
