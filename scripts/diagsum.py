import re,sys
t=open(sys.argv[1],'rb').read().decode('utf-8','replace').replace('\r','')
t=re.sub(r'\x1b\[[0-9;]*m','',t).split('\n')
heads=[l for l in t if l.startswith('==>')][-2:]
hits=[]
for i,l in enumerate(t):
    if re.search(r'(^\s*fail|FAIL|error|refused|assert|panick|Exception|failed)',l) and not re.search(r'0 failed|failed=0|MAX_FAIL',l):
        hits+=t[max(0,i-1):i+6]
def note(ls):
    s='\n'.join(x[:260] for x in ls)[:3900]
    print('::error::'+s.replace('%','%25').replace('\n','%0A'))
note(heads+hits[:45]); note(t[-40:])
