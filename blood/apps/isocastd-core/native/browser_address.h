// Resolve the canonical WHATWG hostname and check every answer, including
// IPv4-mapped literals. Unknown families and empty sets are denied.
static bool web_v4(const uint8_t *b) {
    return b[0]!=0 && b[0]!=127 && b[0]<224 && !(b[0]==169 && b[1]==254);
}
static bool web_v6(const uint8_t *v) {
    static const uint8_t zero[12]={0};
    // Reject multicast, link-local, unspecified, loopback, IPv4-compatible
    // and mapped addresses. Native LAN unicast remains valid for overlays.
    return v[0]!=0xff && !(v[0]==0xfe && (v[1]&0xc0)==0x80) &&
        memcmp(v,zero,12)!=0 && !(v[10]==0xff && v[11]==0xff && !memcmp(v,zero,10));
}
bool iso_browser_public(const uint8_t *host,size_t size) {
    if (!size || size>=256 || memchr(host,0,size) || memchr(host,'%',size)) return false;
    char name[256];
    memcpy(name,host,size); name[size]=0;
    if (name[0]=='[' && size>2 && name[size-1]==']') {
        name[size-1]=0;
        memmove(name,name+1,size-1);
    }
    // A browser may read a dotted component as octal where the system
    // resolver reads decimal. Never resolve ambiguous numeric spellings.
    // The URL parser normally hands us canonical decimal IPv4 already.
    uint8_t literal[16];
    if (strchr(name,':')) {
        return inet_pton(AF_INET6,name,literal)==1 && web_v6(literal);
    } else {
        size_t n=strlen(name);
        if (!n || strspn(name,"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-")!=n) return false;
        bool absolute=name[n-1]=='.';
        if (absolute) name[--n]=0;
        if (!n || name[n-1]=='.') return false;
        const char *label=strrchr(name,'.');
        label=label?label+1:name;
        if (label[strspn(label,"0123456789")]==0 ||
            (label[0]=='0' && (label[1]=='x' || label[1]=='X'))) {
            if (inet_pton(AF_INET,name,literal)!=1) return false;
            for (const char *s=name;*s;s++)
                if (*s=='0' && (s==name || s[-1]=='.') && s[1] && s[1]!='.') return false;
            return web_v4(literal);
        }
        if (absolute) name[n]='.';
    }
    struct addrinfo *list=NULL;
    if (getaddrinfo(name,NULL,NULL,&list) || !list) return false;
    bool ok=true;
    for (struct addrinfo *a=list;a && ok;a=a->ai_next) {
        if (a->ai_family==AF_INET) {
            ok=web_v4((const uint8_t *)&((struct sockaddr_in *)a->ai_addr)->sin_addr);
        } else if (a->ai_family==AF_INET6) {
            const uint8_t *v=(const uint8_t *)&((struct sockaddr_in6 *)a->ai_addr)->sin6_addr;
            ok=web_v6(v);
        } else ok=false;
    }
    freeaddrinfo(list);
    return ok;
}
