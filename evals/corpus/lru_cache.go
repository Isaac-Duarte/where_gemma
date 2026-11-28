package cache

import "container/list"

type LRU struct {
	cap   int
	ll    *list.List
	items map[string]*list.Element
}

func (c *LRU) Get(k string) (any, bool) {
	if e, ok := c.items[k]; ok {
		c.ll.MoveToFront(e)
		return e.Value, true
	}
	return nil, false
}
