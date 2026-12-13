---
name: feature-recount
description: Recount docs/we-features.md after a row changes status or a feature is added, and update its summary line (and README.md at 1.x.0). Use in any PR that touches the feature list.
---

# Feature recount

1. Change the rows first, following [the feature list rule](../../rules/feature-list.md).
2. Count:
   ```sh
   python3 -c "import re,collections;s=open('docs/we-features.md').read();c=collections.Counter(re.findall(r'^\|[^|]+\| (done|partly|missing) \|',s,re.M));n=sum(c.values());print(dict(c),n,round(100*(c['done']+c['partly']/2)/n,1))"
   ```
   A feature counts 1 when done, 0.5 when partly done, 0 when missing.
3. Update the summary line at the top of `docs/we-features.md`: total, done, partly, missing, and the rounded percentage done and still to do.
4. At a 1.x.0 release, copy the percentage into README.md.
