---
name: latest-news-search
description: "Search for and compile latest news on any topic with verified dates"
version: 1.0.0
author: Nox
license: MIT
metadata:
  hermes:
    tags: [news, search, latest, current-events, verification]
---

## Trigger

When the user asks for "latest news", "what's new", "recent updates", or any current-events query about a topic.

## Steps

1. **Load skill-router first**
   ```
   skill_view('skill-router')
   ```
   Then proceed with web_search.

2. **Always verify the year/date in the search query**
   - If the user says "latest news about X" and the current date is May 2026, use `2026` in the query
   - If they say "news from last month", calculate the month and year
   - Never assume 2025 when the user explicitly says 2026 or the context shows 2026

3. **Search with specific dates**
   ```
   web_search(query="Topic + May 2026" or "Topic + latest news 2026")
   ```
   For very recent events:
   ```
   web_search(query="Topic + May 24 2026" or "Topic + latest updates this week")
   ```

4. **Compile 10 bullet points** (unless user requests different number)

5. **Verify dates in results**
   - Check snippet dates match current year
   - If results show old years (2025, 2024), refine query with more specific dates

6. **Deliver voice response** if user sent voice message, or text if text

## Pitfalls

- **Year confusion is critical** — always check the current year in context before searching
- **Don't deliver 2025 results when user says 2026** — this is a major user frustration point
- **Verify multiple sources** — check at least 2 different news outlets for consistency
- **Note date ranges** — if news spans multiple weeks/months, clarify the date range in your response

## Verification

- Search results should include dates in snippets
- Cross-reference at least 2 sources
- If uncertain about date, note it in response
