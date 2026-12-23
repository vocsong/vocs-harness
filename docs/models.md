# Models

## Signing in

For Claude, one of these:

```sh
ant auth login            # opens the browser; the ant CLI is Anthropic's
export ANTHROPIC_API_KEY=sk-ant-…
```

The [`ant` CLI](https://platform.claude.com/docs/en/cli-sdks-libraries/cli/quickstart) signs in to
your Claude Console account, and `vh` finds that by itself. Subscriptions such as Claude Pro or
ChatGPT Plus cannot be used.

Other providers need their key in the environment:

| Provider | Variable |
| --- | --- |
| `openai` | `OPENAI_API_KEY` |
| `google` | `GEMINI_API_KEY` |
| `openrouter` | `OPENROUTER_API_KEY` |
| `xai` | `XAI_API_KEY` |
| `deepseek` | `DEEPSEEK_API_KEY` |
| `mistral` | `MISTRAL_API_KEY` |
| `groq` | `GROQ_API_KEY` |
| `cerebras` | `CEREBRAS_API_KEY` |
| `moonshotai` | `MOONSHOT_API_KEY` |
| `zai` | `ZAI_API_KEY` |
| `ollama`, `lmstudio`, `llamacpp` | none; they run on your machine, at their usual ports |

`vh doctor` shows which of them are ready.

## Choosing one

Without a choice, `vh` uses Claude Opus 5.6. `-m`, `/model` and the [setting](settings.md) `model`
take:

| | |
| --- | --- |
| `opus`, `sonnet`, `haiku`, `fable` | the newest Claude model of that name |
| `claude-sonnet-5-5` | an exact model |
| `openai/gpt-5.5` | a model of a certain provider, also one that is not in the list |
| `sonnet:high` | any of these with an [effort](#effort) |
| `gpt-5.5-pro`, `gemini` | an id or a part of a name, if it fits one model only. Otherwise you see which ones it fits |

`vh models` lists the models that you can use, `vh models gpt` also those of providers without a key.
Prices and limits come with `vh`; the cost that it shows is calculated with them.

You can switch at any time, to every model whose provider has credentials. The conversation goes on,
and the next request sends it to the new model in full, because a prompt cache belongs to one model.

> [!NOTE]
> Claude Opus 5.6 and Claude Fable 5.2 are only available to organizations that let Anthropic keep
> data for 30 days. Without that, choose for example `claude-opus-5-5`.

## Effort

`low`, `medium`, `high`, `xhigh` or `max`: how much the model thinks and how thoroughly it works. If
you do not choose, it is the one that its maker recommends, for Claude Opus 5.6 `medium`. A model
that lacks a level gets the next lower one.

Changing the effort during a conversation keeps Claude's prompt cache.

## Subagents

[Subagents](customizing.md#subagents) use the same model, unless their type names one or the setting
`subagents.model` does.

## Refusals

A model may decline a request. The recent Claude models can then let another Claude model answer in
the same request. `vh` turns that on; `"fallbacks": false` turns it off. If nobody answers, the run
ends with the reason, and the refusal stays out of the conversation.

## Your own providers

Everything that speaks the format of OpenAI's Chat Completions, OpenAI's Responses or Anthropic's
Messages can be used:

```json
{
  "providers": {
    "work": {
      "baseUrl": "https://llm.example.com/v1",
      "apiKey": "$WORK_KEY",
      "headers": { "X-Team": "tools" },
      "models": [
        {
          "id": "big-model",
          "name": "Big Model",
          "contextWindow": 200000,
          "maxOutput": 32000,
          "cost": { "input": 1, "output": 4, "cacheRead": 0.1, "cacheWrite": 0 },
          "images": true,
          "reasoning": true
        }
      ]
    },
    "claude-proxy": { "api": "anthropic", "baseUrl": "https://proxy.example.com" },
    "ollama": { "baseUrl": "http://192.168.1.20:11434/v1" }
  }
}
```

The model is then `work/big-model`.

| | |
| --- | --- |
| `api` | `openai` (Chat Completions, the default; also `openai-chat`), `openai-responses` or `anthropic` |
| `baseUrl` | the address, up to the part that is the same for all requests |
| `apiKey` | the key, best as `$NAME` from the environment. Without one, none is sent |
| `headers` | further headers |
| `models` | models that `vh` does not know, or changes to those that it does |

In `models`, only `id` is needed. Without the rest, `vh` assumes a context of 128,000 tokens, answers of
up to 16,384 tokens, no images and no reasoning. `cost` is in dollars per million tokens. With
`reasoning`, the model gets the effort.

An entry with the name of a known provider changes that one, for example its address. A provider with
the api `anthropic` and no `models` offers all Claude models.

## Compaction

When a conversation gets too long, the model writes a summary, and the work goes on with that. This
happens at 400,000 tokens for models with a context of 800,000 or more, and otherwise when about a
fifth of the context is left. `compaction.atTokens` sets another limit, and `compaction.auto` turns it
off.

The new context has the summary, your last message word for word, and the current instructions and
tools. The old messages stay in the session file, so you can still [go back](sessions.md#going-back)
to them.

`/compact` does it now. `/compact keep the list of open bugs` says what matters.

## When a provider is busy

`vh` repeats a request that failed because the provider is overloaded, limits the rate or cannot be
reached: up to eight times (`maxRetries`), after 1 s, then 2 s, 4 s and so on up to 32 s. If the
provider says how long to wait, `vh` waits that long, but not more than two minutes.
