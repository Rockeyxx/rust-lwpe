import sys,re,collections
agg=collections.Counter(); cur=None
for line in open(sys.argv[1]):
    if re.match(r"^[0-9a-f]+-[0-9a-f]+ ",line):
        p=line.split(); cur=p[5] if len(p)>5 else "[anon]"
        if cur.startswith("/dev/dri"): cur="/dev/dri (GPU BO mmap)"
        cur=re.sub(r"\.so[.\d]*$",".so",cur)
    elif line.startswith("Private_Dirty:"):
        agg[cur]+=int(line.split()[1])
tot=sum(agg.values()); print(f"total Private_Dirty {tot/1024:.1f} MiB")
for k,v in agg.most_common(int(sys.argv[2]) if len(sys.argv)>2 else 12): print(f"{v/1024:8.1f} MiB {k}")
